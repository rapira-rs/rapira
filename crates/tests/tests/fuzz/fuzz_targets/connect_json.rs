//! Transcodes Connect JSON to binary, back to JSON and to binary again, and compares the two decoded messages.

#![no_main]

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use buffa_descriptor::reflect::{ReflectMessageMut, Value};
use buffa_descriptor::{DynamicMessage, DynamicMessageSeed};
use bytes::Bytes;
use connectrpc::{CodecFormat, ErrorCode};
use rapira_grpc::dispatch::encode;
use rapira_grpc::schema::{Method, Schema, Source};
use serde::de::DeserializeSeed as _;

const SAMPLE_BINPB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/grpc/sample.binpb");
const ECHO: &str = "rapira.test.fuzz.v1.FuzzService/Echo";
// The field numbers of float_value and double_value in sample.proto.
const FLOAT: u32 = 11;
const DOUBLE: u32 = 12;
// Below these bounds, no valid Sample JSON can exceed the 32 MiB memory budget or the 100-level proto recursion limit.
const SAFE_MEMORY_JSON_BYTES: usize = 16_384;
const SAFE_CONTAINER_DEPTH: usize = 45;

static SCHEMA: LazyLock<Schema> = LazyLock::new(|| {
    Schema::load(&Source::File(SAMPLE_BINPB.into()), None).expect("loading sample.binpb")
});

fn decode(s: &Schema, m: &Method, bytes: &[u8]) -> DynamicMessage {
    DynamicMessage::decode(Arc::clone(s.pool()), m.input, bytes)
        .expect("decoding a transcoded message")
}

/// An absent field is +0.0. All NaN payloads compare equal.
fn float_bits(msg: &DynamicMessage, number: u32) -> Option<u64> {
    match msg.field_by_number(number) {
        None => Some(0),
        Some(Value::F32(f)) => (!f.is_nan()).then_some(u64::from(f.to_bits())),
        Some(Value::F64(f)) => (!f.is_nan()).then_some(f.to_bits()),
        Some(other) => panic!("float field {other:?}"),
    }
}

/// DynamicMessage::PartialEq uses IEEE-754 float equality where NaN != NaN, so compare float fields by bits and clear them before comparing the rest.
fn assert_messages_equal(c: &Schema, m: &Method, mut a: DynamicMessage, mut b: DynamicMessage) {
    for number in [FLOAT, DOUBLE] {
        assert_eq!(
            float_bits(&a, number),
            float_bits(&b, number),
            "field {number}"
        );
        let field = c
            .pool()
            .message(m.input)
            .field(number)
            .expect("a float field");
        a.clear(field);
        b.clear(field);
    }
    // A map compares as a sorted list of entries, so the entry order does not matter.
    assert_eq!(a, b, "decoded messages differ");
}

fn max_json_depth(s: &str) -> usize {
    let mut in_string = false;
    let mut escape = false;
    let mut depth = 0usize;
    let mut max_depth = 0usize;
    for b in s.bytes() {
        if in_string {
            if escape {
                escape = false;
            } else if b == b'\\' {
                escape = true;
            } else if b == b'"' {
                in_string = false;
            }
            continue;
        }
        match b {
            b'"' => in_string = true,
            b'{' | b'[' => {
                depth += 1;
                max_depth = max_depth.max(depth);
            }
            b'}' | b']' => depth = depth.saturating_sub(1),
            _ => {}
        }
    }
    max_depth
}

fn reference_json_to_proto(c: &Schema, m: &Method, json: &str) -> Option<Vec<u8>> {
    let mut de = serde_json::Deserializer::from_str(json);
    let msg = DynamicMessageSeed::new(Arc::clone(c.pool()), m.input)
        .ignore_unknown_fields(true)
        .deserialize(&mut de)
        .ok()?;
    de.end().ok()?;
    Some(msg.encode_to_vec())
}

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let c = &*SCHEMA;
    let m = c.method(ECHO).expect("the Echo route");
    let ref_proto = std::str::from_utf8(data)
        .ok()
        .and_then(|s| reference_json_to_proto(c, m, s).map(|bytes| (s, bytes)));
    let p1 = match c.json_to_proto(m, data) {
        Ok(p1) => p1,
        Err(err) => {
            if let Some((s, _)) = ref_proto {
                let depth = max_json_depth(s);
                let msg = err.to_string();
                let allowed_recursion =
                    depth > SAFE_CONTAINER_DEPTH && msg.contains("recursion limit");
                let allowed_memory =
                    data.len() > SAFE_MEMORY_JSON_BYTES && msg.contains("memory limit");
                assert!(
                    allowed_recursion || allowed_memory,
                    "json_to_proto rejected input accepted by DynamicMessageSeed (len={}, depth={depth}): {msg}",
                    data.len()
                );
            }
            return;
        }
    };
    let (_, ref_bytes) =
        ref_proto.expect("json_to_proto accepted input that DynamicMessageSeed rejected");
    let p1 = Bytes::from(p1);
    let reply = |until| encode(c, *m, ECHO, CodecFormat::Json, p1.clone(), until);
    let j1 = reply(None).expect("an accepted message must encode");
    let err = reply(Some(Instant::now())).expect_err("expired reply");
    assert_eq!(err.code, ErrorCode::DeadlineExceeded);
    let m1 = decode(c, m, &p1);
    let m_ref = decode(c, m, &ref_bytes);
    assert_messages_equal(c, m, m1.clone(), m_ref);
    let p2 = c.json_to_proto(m, &j1).unwrap_or_else(|e| {
        panic!(
            "json_to_proto of its own output {}: {e}",
            String::from_utf8_lossy(&j1)
        )
    });
    let m2 = decode(c, m, &p2);
    assert_messages_equal(c, m, m1, m2);
});
