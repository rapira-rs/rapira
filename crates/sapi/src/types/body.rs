use bytes::{Buf, Bytes};
use std::sync::{Arc, Mutex, MutexGuard};

/// Inline single-frame storage avoids a `Vec<Bytes>` heap allocation on single-chunk POST bodies.
#[derive(Default)]
pub(super) enum ChunkParts {
    #[default]
    Empty,
    Single([Bytes; 1]),
    Many(Vec<Bytes>),
}

impl ChunkParts {
    #[inline]
    fn as_slice(&self) -> &[Bytes] {
        match self {
            Self::Empty => &[],
            Self::Single(one) => one.as_slice(),
            Self::Many(many) => many.as_slice(),
        }
    }

    fn as_mut_slice(&mut self) -> &mut [Bytes] {
        match self {
            Self::Empty => &mut [],
            Self::Single(one) => one,
            Self::Many(parts) => parts,
        }
    }
}

#[derive(Default)]
struct ChunkPosition {
    part: usize,
    /// A seek can skip bytes in parts that PHP has not buffered yet.
    offset: usize,
}

impl ChunkPosition {
    fn read(&mut self, parts: &[Bytes], dst: &mut [u8]) -> usize {
        let mut copied = 0;
        while copied < dst.len()
            && let Some(part) = parts.get(self.part)
        {
            if self.offset < part.len() {
                let take = (part.len() - self.offset).min(dst.len() - copied);
                dst[copied..copied + take].copy_from_slice(&part[self.offset..self.offset + take]);
                self.offset += take;
                copied += take;
                if self.offset < part.len() {
                    break;
                }
            }
            self.offset -= part.len();
            self.part += 1;
        }
        copied
    }
}

/// The raw body as the transport delivered it. It has one part per received data frame, and it leaves out empty frames. Each consumer makes its one copy from the parts.
#[derive(Default)]
pub struct Chunks {
    parts: ChunkParts,
    /// The sum of the part lengths.
    len: usize,
}

impl Chunks {
    pub fn single(bytes: Bytes) -> Self {
        if bytes.is_empty() {
            return Self::default();
        }
        let len = bytes.len();
        Self {
            parts: ChunkParts::Single([bytes]),
            len,
        }
    }

    pub fn new(mut parts: Vec<Bytes>) -> Self {
        parts.retain(|p| !p.is_empty());
        let len = parts.iter().map(Bytes::len).sum();
        let storage = if parts.is_empty() {
            ChunkParts::Empty
        } else {
            match <[Bytes; 1]>::try_from(parts) {
                Ok(one) => ChunkParts::Single(one),
                Err(many) => ChunkParts::Many(many),
            }
        };
        Self {
            parts: storage,
            len,
        }
    }

    pub fn len(&self) -> usize {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    pub fn parts(&self) -> &[Bytes] {
        self.parts.as_slice()
    }
}

/// Keep the original Content-Length when a parser consumes the transport.
pub struct CgiBody {
    pub(crate) len: usize,
    source: ChunkParts,
    shared: Option<Arc<BodyData>>,
}

impl From<Chunks> for CgiBody {
    fn from(body: Chunks) -> Self {
        Self {
            len: body.len,
            source: body.parts,
            shared: None,
        }
    }
}

impl CgiBody {
    fn share(&mut self) -> &Arc<BodyData> {
        self.shared.get_or_insert_with(|| {
            Arc::new(BodyData::Input(Box::new(Mutex::new(InputBuffer {
                parts: std::mem::take(&mut self.source),
                ..InputBuffer::default()
            }))))
        })
    }

    /// PHP gives the form handler the unread suffix. Existing handles keep
    /// their buffer. A second parse starts with an empty transport.
    pub fn buffer_form(&mut self) {
        let body = match self.shared.as_deref() {
            None => Chunks {
                parts: std::mem::take(&mut self.source),
                len: self.len,
            },
            Some(BodyData::Input(input)) => lock_input(input).take_unread(),
            Some(BodyData::Fixed(_)) => Chunks::default(),
        };
        self.shared = Some(Arc::new(BodyData::Fixed(body)));
    }

    /// Each PHP stream starts at byte zero of its own view of the input.
    pub fn cursor(&mut self, view: BodyView) -> BodyCursor {
        if matches!(view, BodyView::Raw) && self.shared.is_none() {
            let body = Chunks {
                parts: std::mem::take(&mut self.source),
                len: self.len,
            };
            self.shared = Some(Arc::new(BodyData::Fixed(body)));
        }
        let data = self.share();
        let data = match (view, data.as_ref()) {
            // After a size warning the handler sees only the current buffer.
            // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/php_variables.c#L439-L450
            (BodyView::Form, BodyData::Input(input)) => {
                let input = lock_input(input);
                Arc::new(BodyData::Fixed(input.snapshot()))
            }
            _ => Arc::clone(data),
        };
        BodyCursor {
            data,
            chunk: ChunkPosition::default(),
            stream_offset: 0,
        }
    }

    /// The multipart parser consumes bytes without adding them to `php://input`.
    pub fn read_post(&mut self, dst: &mut [u8]) -> usize {
        let BodyData::Input(input) = self.share().as_ref() else {
            return 0;
        };
        lock_input(input).read_post(dst)
    }
}

fn lock_input(input: &Mutex<InputBuffer>) -> MutexGuard<'_, InputBuffer> {
    input.lock().unwrap_or_else(|e| e.into_inner())
}

enum BodyData {
    Fixed(Chunks),
    /// Boxed so `BodyData` keeps the size of `Fixed(Chunks)` on the fast path.
    Input(Box<Mutex<InputBuffer>>),
}

// PHP advances the transport by the read size, independent of the seek
// position. Multipart reads advance the transport without filling the buffer.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/php_fopen_wrapper.c#L74-L102
#[derive(Default)]
pub(super) struct InputBuffer {
    pub(super) parts: ChunkParts,
    /// The first unread frame. Earlier slots hold buffered bytes or are empty
    /// if the multipart parser consumed them.
    next: usize,
    consumed: usize,
    buffered: usize,
    /// Unread bytes in the last buffered frame.
    unbuffered_tail: usize,
    /// A parser can consume the tail without growing the list of frames.
    pending: Bytes,
}

impl InputBuffer {
    // A warning leaves the transport intact. Trim only the copy for the form handler.
    pub(super) fn snapshot(&self) -> Chunks {
        if self.buffered == 0 {
            return Chunks::default();
        }
        let slice = &self.parts.as_slice()[..self.next];
        if let [part] = slice {
            debug_assert!(self.unbuffered_tail < part.len());
            let mut part = part.clone();
            part.truncate(part.len() - self.unbuffered_tail);
            return Chunks::single(part);
        }
        let mut parts: Vec<Bytes> = slice.iter().filter(|p| !p.is_empty()).cloned().collect();
        if let Some(last) = parts.last_mut() {
            debug_assert!(self.unbuffered_tail < last.len());
            last.truncate(last.len() - self.unbuffered_tail);
        }
        Chunks::new(parts)
    }

    fn take_unread(&mut self) -> Chunks {
        self.split_unread_tail();
        let len = self.parts.as_slice().len();
        if self.next == len {
            return Chunks::single(std::mem::take(&mut self.pending));
        }
        if self.next == 0 {
            return match std::mem::take(&mut self.parts) {
                ChunkParts::Empty => Chunks::default(),
                ChunkParts::Single([one]) => Chunks::single(one),
                ChunkParts::Many(parts) => Chunks::new(parts),
            };
        }
        let ChunkParts::Many(parts) = &mut self.parts else {
            unreachable!("0 < next < len requires multiple frames");
        };
        let tail = parts.split_off(self.next);
        if self.pending.is_empty() {
            Chunks::new(tail)
        } else {
            let mut out = Vec::with_capacity(1 + tail.len());
            out.push(std::mem::take(&mut self.pending));
            out.extend(tail);
            Chunks::new(out)
        }
    }

    pub(super) fn fill(&mut self, count: usize) {
        if !self.pending.is_empty() {
            let unread = std::mem::take(&mut self.pending);
            match &mut self.parts {
                ChunkParts::Single([first]) => {
                    self.parts = ChunkParts::Many(vec![std::mem::take(first), unread]);
                }
                ChunkParts::Many(parts) => parts.insert(self.next, unread),
                ChunkParts::Empty => unreachable!("a partial read needs a frame"),
            }
        }
        while self.unbuffered_tail < count
            && let Some(bytes) = self.parts.as_slice().get(self.next)
        {
            self.unbuffered_tail += bytes.len();
            self.next += 1;
        }
        let take = count.min(self.unbuffered_tail);
        self.unbuffered_tail -= take;
        self.consumed += take;
        self.buffered += take;
    }

    /// Splits the unread tail off the last buffered part into `pending`.
    /// Each part is nonempty and `fill()` stops once `unbuffered_tail >= count`, so
    /// `unbuffered_tail` stays strictly less than `parts[next - 1].len()`.
    fn split_unread_tail(&mut self) {
        if self.unbuffered_tail == 0 {
            return;
        }
        let last = &mut self.parts.as_mut_slice()[self.next - 1];
        debug_assert!(self.unbuffered_tail < last.len());
        self.pending = last.split_off(last.len() - self.unbuffered_tail);
        self.unbuffered_tail = 0;
    }

    pub(super) fn read_post(&mut self, dst: &mut [u8]) -> usize {
        self.split_unread_tail();
        let mut copied = self.pending.len().min(dst.len());
        self.pending.copy_to_slice(&mut dst[..copied]);
        while copied < dst.len()
            && let Some(part) = self.parts.as_mut_slice().get_mut(self.next)
        {
            let take = part.len().min(dst.len() - copied);
            part.copy_to_slice(&mut dst[copied..copied + take]);
            copied += take;
            if part.is_empty() {
                // A retained input must release each frame that the parser consumes.
                *part = Bytes::new();
                self.next += 1;
            }
        }
        self.consumed += copied;
        copied
    }
}

#[repr(u8)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BodyView {
    /// No parser can consume bytes from this request.
    Raw = 0,
    /// `php://input` shares the transport with a parser.
    Input = 1,
    /// The URL-encoded POST handler reads the SAPI buffer.
    Form = 2,
}

impl BodyView {
    pub(crate) fn from_ffi(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Raw),
            1 => Some(Self::Input),
            2 => Some(Self::Form),
            _ => None,
        }
    }
}

/// Independent seekable cursor over the request bytes.
pub struct BodyCursor {
    data: Arc<BodyData>,
    chunk: ChunkPosition,
    stream_offset: usize,
}

impl BodyCursor {
    pub(crate) fn fixed_len(&self) -> Option<usize> {
        match self.data.as_ref() {
            BodyData::Fixed(body) => Some(body.len),
            BodyData::Input(_) => None,
        }
    }

    pub fn read(&mut self, dst: &mut [u8]) -> usize {
        let bytes = match self.data.as_ref() {
            BodyData::Fixed(body) => self.chunk.read(body.parts(), dst),
            BodyData::Input(input) => {
                let mut input = lock_input(input);
                if self.stream_offset.saturating_add(dst.len()) > input.consumed {
                    input.fill(dst.len());
                }
                let count = dst
                    .len()
                    .min(input.buffered.saturating_sub(self.stream_offset));
                self.chunk.read(input.parts.as_slice(), &mut dst[..count])
            }
        };
        self.stream_offset += bytes;
        bytes
    }

    /// Repositions the cursor following `php_stream_memory_seek` semantics. Returns `None` on invalid whence or negative target position.
    pub fn seek(&mut self, offset: i64, whence: i32) -> Option<i64> {
        let base = match whence {
            libc::SEEK_SET => 0,
            libc::SEEK_CUR => self.stream_offset,
            libc::SEEK_END => match self.data.as_ref() {
                BodyData::Fixed(body) => body.len,
                BodyData::Input(input) => lock_input(input).buffered,
            },
            _ => return None,
        };
        let target = i64::try_from(base).ok()?.checked_add(offset)?;
        self.stream_offset = usize::try_from(target).ok()?;
        self.chunk = ChunkPosition {
            part: 0,
            offset: self.stream_offset,
        };
        Some(target)
    }
}
