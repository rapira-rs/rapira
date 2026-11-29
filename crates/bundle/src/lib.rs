//! Indexed zstd application bundles, `libsui` binary embedding, and content-addressed extraction.

pub mod archive;
pub mod embed;

pub use archive::{
    Bundle, Entry, EntryKind, ExtractedBundle, Manifest, PackOptions, decode, extract_to_dir,
    pack_dir,
};
pub use embed::{
    binary_has_embedded_bundle, embed_into_binary, has_embedded_bundle, load_embedded,
};

/// Section name embedded by `libsui` (<= 16 bytes for Mach-O compatibility).
pub const SECTION_NAME: &str = "rapira_app";
