//! Transcodes Connect JSON to binary, back to JSON and to binary again, and compares the two decoded messages.

#![no_main]

use std::sync::{Arc, LazyLock};
use std::time::Instant;

use buffa_descriptor::DynamicMessage;
use buffa_descriptor::reflect::{ReflectMessageMut, Value};
use bytes::Bytes;
use connectrpc::{CodecFormat, ErrorCode};
use rapira_grpc::dispatch::encode;
use rapira_grpc::schema::{Method, Schema, Source};

const SAMPLE_BINPB: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/grpc/sample.binpb");
const ECHO: &str = "rapira.test.fuzz.v1.FuzzService/Echo";
// The field numbers of float_value and double_value in sample.proto.
const FLOAT: u32 = 11;
const DOUBLE: u32 = 12;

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

libfuzzer_sys::fuzz_target!(|data: &[u8]| {
    let c = &*SCHEMA;
    let m = c.method(ECHO).expect("the Echo route");
    // A rejected input has no round trip to compare.
    let Ok(p1) = c.json_to_proto(m, data) else {
        return;
    };
    let p1 = Bytes::from(p1);
    let reply = |until| encode(c, *m, ECHO, CodecFormat::Json, p1.clone(), until);
    let j1 = reply(None).expect("an accepted message must encode");
    let err = reply(Some(Instant::now())).expect_err("expired reply");
    assert_eq!(err.code, ErrorCode::DeadlineExceeded);
    let mut m1 = decode(c, m, &p1);
    let p2 = c.json_to_proto(m, &j1).unwrap_or_else(|e| {
        panic!(
            "json_to_proto of its own output {}: {e}",
            String::from_utf8_lossy(&j1)
        )
    });
    let mut m2 = decode(c, m, &p2);
    // DynamicMessage::PartialEq uses IEEE-754 float equality where NaN != NaN, so compare float fields by bits and clear them before comparing the rest.
    for number in [FLOAT, DOUBLE] {
        assert_eq!(
            float_bits(&m1, number),
            float_bits(&m2, number),
            "field {number}"
        );
        let field = c
            .pool()
            .message(m.input)
            .field(number)
            .expect("a float field");
        m1.clear(field);
        m2.clear(field);
    }
    // A map compares as a sorted list of entries, so the entry order does not matter.
    assert_eq!(m1, m2, "the round trip changed the message");
});
