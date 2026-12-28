//! Single-pass memory and recursion budget for reflective Connect JSON decoding with `buffa-descriptor`.

use std::cell::Cell;
use std::fmt;
use std::mem::size_of;
use std::sync::Arc;

use buffa_descriptor::reflect::{MapKey, Value};
use buffa_descriptor::{
    DescriptorPool, DynamicMessage, DynamicMessageSeed, FieldKind, MessageIndex, SingularKind,
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

// Heap charges derived from public `buffa_descriptor` types so layout changes stay tracked.
const VALUE_BYTES: usize = size_of::<Value>();
// Each non-empty `DynamicMessage` allocates one `BTreeMap<u32, Value>` leaf node (11 entries plus header).
const LEAF_NODE_BYTES: usize = 11 * (size_of::<u32>() + VALUE_BYTES) + 16;
const MSG_BYTES: usize = LEAF_NODE_BYTES + VALUE_BYTES;
const DYNAMIC_CONTAINER_BYTES: usize = LEAF_NODE_BYTES * 2 + VALUE_BYTES;
// `MapValue::from_entries` holds two `Vec<(MapKey, Value)>` buffers during dedup.
const MAP_ENTRY_BYTES: usize = 2 * size_of::<(MapKey, Value)>();
// `FieldMask` splits on ',' into `Value::String` entries plus each segment's heap string.
const FIELD_MASK_SEGMENT_BYTES: usize = VALUE_BYTES + size_of::<String>();
// Temporary DOM charges while buffering an `Any` object before checking `@type`.
const JSON_VALUE_BYTES: usize = size_of::<serde_json::Value>();
// Each non-empty `serde_json::Map` allocates one `BTreeMap<String, Value>` leaf node (11 entries plus header).
const JSON_LEAF_NODE_BYTES: usize = 11 * (size_of::<String>() + JSON_VALUE_BYTES) + 16;
const JSON_MAP_ENTRY_BYTES: usize = size_of::<(String, serde_json::Value)>() + 16;
// First push into an empty `Vec<serde_json::Value>` allocates capacity for 4 elements, and the seed charges 1 element.
const JSON_VEC_INIT_OVERHEAD_BYTES: usize = 3 * JSON_VALUE_BYTES;
// Matches `serde_json`'s default recursion limit so malicious unknown fields in `Any` cannot blow the stack.
const MAX_ANY_DOM_DEPTH: u32 = 128;

const WKT_TARGETS: [(&str, Target); 17] = [
    ("google.protobuf.Value", Target::DynamicValue),
    ("google.protobuf.ListValue", Target::DynamicList),
    ("google.protobuf.Struct", Target::DynamicStruct),
    ("google.protobuf.FieldMask", Target::FieldMask),
    ("google.protobuf.Any", Target::Any),
    ("google.protobuf.Empty", Target::Empty),
    ("google.protobuf.Timestamp", Target::ScalarWkt),
    ("google.protobuf.Duration", Target::ScalarWkt),
    ("google.protobuf.DoubleValue", Target::ScalarWkt),
    ("google.protobuf.FloatValue", Target::ScalarWkt),
    ("google.protobuf.Int64Value", Target::ScalarWkt),
    ("google.protobuf.UInt64Value", Target::ScalarWkt),
    ("google.protobuf.Int32Value", Target::ScalarWkt),
    ("google.protobuf.UInt32Value", Target::ScalarWkt),
    ("google.protobuf.BoolValue", Target::ScalarWkt),
    ("google.protobuf.StringValue", Target::ScalarWkt),
    ("google.protobuf.BytesValue", Target::ScalarWkt),
];

/// Precomputed well-known type lookup table built once per `DescriptorPool`.
pub(crate) struct JsonPlan {
    wkt_targets: Vec<(MessageIndex, Target)>,
}

impl JsonPlan {
    pub(crate) fn new(pool: &DescriptorPool) -> Self {
        let mut wkt_targets = Vec::new();
        for (name, target) in WKT_TARGETS {
            if let Some(idx) = pool.message_index(name) {
                wkt_targets.push((idx, target));
            }
        }
        Self { wkt_targets }
    }

    fn target_for_message(&self, idx: MessageIndex) -> Target {
        for &(wkt_idx, target) in &self.wkt_targets {
            if wkt_idx == idx {
                return target;
            }
        }
        Target::Message(idx)
    }
}

/// Decodes one Connect JSON message while bounding estimated `DynamicMessage` memory to `limit` bytes and protobuf nesting to `buffa::RECURSION_LIMIT`.
pub(crate) fn decode_json_bounded(
    pool: Arc<DescriptorPool>,
    plan: &JsonPlan,
    msg_idx: MessageIndex,
    json: &str,
    limit: usize,
) -> Result<DynamicMessage, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(json);
    let budget = Budget {
        pool: &pool,
        plan,
        remaining: Cell::new(limit),
    };
    let target = plan.target_for_message(msg_idx);
    let msg = DynamicMessageSeed::new(Arc::clone(&pool), msg_idx)
        .ignore_unknown_fields(true)
        .deserialize(BudgetDeserializer {
            inner: &mut de,
            budget: &budget,
            mode: Mode::Value {
                target,
                depth: buffa::RECURSION_LIMIT,
            },
        })?;
    de.end()?;
    Ok(msg)
}

#[derive(Clone, Copy)]
enum Target {
    Message(MessageIndex),
    /// Singular message field; `null` leaves it unset (except `Value`), non-null descends by 1.
    FieldMsg(MessageIndex),
    ListScalar,
    ListMsg(MessageIndex),
    MapScalar,
    MapMsg(MessageIndex),
    Scalar,
    ScalarWkt,
    FieldMask,
    Empty,
    DynamicValue,
    DynamicList,
    DynamicStruct,
    Any,
    Ignore,
}

impl Target {
    /// Matches `buffa-descriptor`: WKTs other than `Empty` wrap their JSON form in `{"@type": ..., "value": ...}` inside `Any`.
    fn uses_any_value_wrapping(self) -> bool {
        matches!(
            self,
            Self::ScalarWkt
                | Self::FieldMask
                | Self::DynamicValue
                | Self::DynamicList
                | Self::DynamicStruct
                | Self::Any
        )
    }
}

fn resolve_field(pool: &DescriptorPool, msg_idx: MessageIndex, key: &str) -> Target {
    let md = pool.message(msg_idx);
    let fd = if let Some(ext_name) = key.strip_prefix('[').and_then(|k| k.strip_suffix(']')) {
        pool.extension_by_name(ext_name)
            .filter(|ext| ext.extendee() == msg_idx)
            .map(|ext| ext.field())
    } else {
        md.field_by_name(key)
    };
    let Some(fd) = fd else {
        return Target::Ignore;
    };
    match fd.kind() {
        FieldKind::Singular(SingularKind::Message(child)) => Target::FieldMsg(child),
        FieldKind::Singular(_) => Target::Scalar,
        FieldKind::List(SingularKind::Message(child)) => Target::ListMsg(child),
        FieldKind::List(_) => Target::ListScalar,
        FieldKind::Map {
            value: SingularKind::Message(child),
            ..
        } => Target::MapMsg(child),
        FieldKind::Map { .. } => Target::MapScalar,
    }
}

fn resolve_any_type(pool: &DescriptorPool, type_url: &str) -> Option<MessageIndex> {
    let name = type_url.rsplit('/').next()?;
    pool.message_index(name)
}

fn descend<E: de::Error>(depth: u32, levels: u32) -> Result<u32, E> {
    depth
        .checked_sub(levels)
        .ok_or_else(|| E::custom("JSON recursion limit exceeded"))
}

struct StrCharge {
    base: usize,
    count_commas: bool,
}

struct ResolvedValue {
    target: Target,
    depth: u32,
}

struct SeqPlan {
    charge: usize,
    elem_target: Target,
    elem_depth: u32,
    elem_descend: u32,
}

struct MapPlan {
    charge: usize,
    kind: MapKind,
    depth: u32,
}

struct KeyStep<'a> {
    mode: Mode<'a>,
    charge_entry: bool,
}

struct ValueStep {
    target: Target,
    descend_by: u32,
}

struct Budget<'a> {
    pool: &'a DescriptorPool,
    plan: &'a JsonPlan,
    remaining: Cell<usize>,
}

impl Budget<'_> {
    fn charge<E: de::Error>(&self, bytes: usize) -> Result<(), E> {
        let rem = self.remaining.get();
        if bytes > rem {
            return Err(E::custom("JSON element memory limit exceeded"));
        }
        self.remaining.set(rem - bytes);
        Ok(())
    }

    fn charge_scalar<E: de::Error>(&self, target: Target) -> Result<(), E> {
        let cost = match target {
            Target::DynamicValue | Target::ScalarWkt | Target::FieldMask => MSG_BYTES,
            Target::Ignore => 0,
            _ => VALUE_BYTES,
        };
        self.charge(cost)
    }

    fn charge_str<E: de::Error>(&self, target: Target, s: &str) -> Result<(), E> {
        let StrCharge { base, count_commas } = match target {
            Target::FieldMask => StrCharge {
                base: MSG_BYTES,
                count_commas: true,
            },
            Target::DynamicValue | Target::ScalarWkt => StrCharge {
                base: MSG_BYTES,
                count_commas: false,
            },
            Target::Ignore => return Ok(()),
            _ => StrCharge {
                base: VALUE_BYTES,
                count_commas: false,
            },
        };
        let commas = if count_commas {
            s.as_bytes()
                .iter()
                .filter(|&&b| b == b',')
                .count()
                .saturating_mul(FIELD_MASK_SEGMENT_BYTES)
        } else {
            0
        };
        self.charge(base.saturating_add(s.len()).saturating_add(commas))
    }

    fn seq_plan<E: de::Error>(&self, target: Target, depth: u32) -> Result<SeqPlan, E> {
        Ok(match target {
            Target::DynamicValue => SeqPlan {
                charge: DYNAMIC_CONTAINER_BYTES,
                elem_target: Target::DynamicValue,
                elem_depth: descend(depth, 1)?,
                elem_descend: 1,
            },
            Target::DynamicList => SeqPlan {
                charge: MSG_BYTES,
                elem_target: Target::DynamicValue,
                elem_depth: depth,
                elem_descend: 1,
            },
            Target::ListMsg(child) => SeqPlan {
                charge: VALUE_BYTES,
                elem_target: self.plan.target_for_message(child),
                elem_depth: depth,
                elem_descend: 1,
            },
            Target::ListScalar => SeqPlan {
                charge: VALUE_BYTES,
                elem_target: Target::Scalar,
                elem_depth: depth,
                elem_descend: 0,
            },
            Target::Ignore => SeqPlan {
                charge: 0,
                elem_target: Target::Ignore,
                elem_depth: depth,
                elem_descend: 0,
            },
            _ => SeqPlan {
                charge: VALUE_BYTES,
                elem_target: Target::Scalar,
                elem_depth: depth,
                elem_descend: 0,
            },
        })
    }
}

#[derive(Clone, Copy)]
enum Mode<'a> {
    Value {
        target: Target,
        depth: u32,
    },
    /// Key of a protobuf message object; resolves the field target for the paired value.
    MessageKey {
        msg_idx: MessageIndex,
        next: &'a Cell<Target>,
    },
    /// Key of a map or `Struct` object whose key string is retained.
    MapKey,
    /// Key of an ignored or `Empty` object.
    IgnoredKey,
}

struct BudgetDeserializer<'a, D> {
    inner: D,
    budget: &'a Budget<'a>,
    mode: Mode<'a>,
}

impl<'a, D> BudgetDeserializer<'a, D> {
    fn wrap<V>(&self, inner: V) -> BudgetVisitor<'a, V> {
        BudgetVisitor {
            inner,
            budget: self.budget,
            mode: self.mode,
        }
    }
}

macro_rules! forward_deserializer {
    ($($method:ident),* $(,)?) => {
        $(
            fn $method<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
                let wrapped = self.wrap(visitor);
                self.inner.$method(wrapped)
            }
        )*
    };
}

impl<'de, D: Deserializer<'de>> Deserializer<'de> for BudgetDeserializer<'_, D> {
    type Error = D::Error;

    forward_deserializer!(
        deserialize_any,
        deserialize_str,
        deserialize_string,
        deserialize_option,
        deserialize_seq,
        deserialize_map,
    );

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f32 f64 char bytes byte_buf
        unit unit_struct newtype_struct tuple tuple_struct struct enum identifier
    }

    // Unknown fields use IgnoredAny and allocate O(1) memory.
    fn deserialize_ignored_any<V: Visitor<'de>>(self, visitor: V) -> Result<V::Value, Self::Error> {
        self.inner.deserialize_ignored_any(visitor)
    }

    fn is_human_readable(&self) -> bool {
        self.inner.is_human_readable()
    }
}

struct BudgetVisitor<'a, V> {
    inner: V,
    budget: &'a Budget<'a>,
    mode: Mode<'a>,
}

impl<'a, V> BudgetVisitor<'a, V> {
    /// Resolves a direct (non-`deserialize_option`) value target, descending by 1 for `FieldMsg` (which occurs for `google.protobuf.Value`).
    fn resolve_value<E: de::Error>(&self) -> Result<ResolvedValue, E> {
        match self.mode {
            Mode::Value {
                target: Target::FieldMsg(child),
                depth,
            } => Ok(ResolvedValue {
                target: self.budget.plan.target_for_message(child),
                depth: descend(depth, 1)?,
            }),
            Mode::Value { target, depth } => Ok(ResolvedValue { target, depth }),
            Mode::MessageKey { .. } | Mode::MapKey | Mode::IgnoredKey => Ok(ResolvedValue {
                target: Target::Ignore,
                depth: 0,
            }),
        }
    }

    fn handle_str<E: de::Error>(&self, s: &str) -> Result<(), E> {
        match self.mode {
            Mode::MessageKey { msg_idx, next } => {
                next.set(resolve_field(self.budget.pool, msg_idx, s));
                Ok(())
            }
            Mode::MapKey => self.budget.charge(s.len()),
            Mode::IgnoredKey => Ok(()),
            Mode::Value { .. } => {
                let resolved = self.resolve_value()?;
                self.budget.charge_str(resolved.target, s)
            }
        }
    }
}

impl<'de, V: Visitor<'de>> Visitor<'de> for BudgetVisitor<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        let resolved = self.resolve_value()?;
        self.budget.charge_scalar(resolved.target)?;
        self.inner.visit_bool(v)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        let resolved = self.resolve_value()?;
        self.budget.charge_scalar(resolved.target)?;
        self.inner.visit_i64(v)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        let resolved = self.resolve_value()?;
        self.budget.charge_scalar(resolved.target)?;
        self.inner.visit_u64(v)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        let resolved = self.resolve_value()?;
        self.budget.charge_scalar(resolved.target)?;
        self.inner.visit_f64(v)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.handle_str(v)?;
        self.inner.visit_str(v)
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.handle_str(v)?;
        self.inner.visit_borrowed_str(v)
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.handle_str(&v)?;
        self.inner.visit_string(v)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        let mode = match self.mode {
            Mode::Value {
                target: Target::FieldMsg(child),
                depth,
            } => Mode::Value {
                target: self.budget.plan.target_for_message(child),
                depth: descend(depth, 1)?,
            },
            other => other,
        };
        self.inner.visit_some(BudgetDeserializer {
            inner: deserializer,
            budget: self.budget,
            mode,
        })
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        let resolved = self.resolve_value()?;
        // JSON null on a repeated or map field leaves the field unset.
        if !matches!(
            resolved.target,
            Target::ListScalar | Target::ListMsg(_) | Target::MapScalar | Target::MapMsg(_)
        ) {
            self.budget.charge_scalar(resolved.target)?;
        }
        self.inner.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        let resolved = self.resolve_value()?;
        let plan = self.budget.seq_plan(resolved.target, resolved.depth)?;
        self.budget.charge(plan.charge)?;
        self.inner.visit_seq(BudgetSeqAccess {
            inner: seq,
            budget: self.budget,
            elem_target: plan.elem_target,
            elem_depth: plan.elem_depth,
            elem_descend: plan.elem_descend,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        let resolved = self.resolve_value()?;
        if matches!(resolved.target, Target::Any) {
            let mut dom_remaining = self.budget.remaining.get();
            let obj = read_bounded_any_map(map, &mut dom_remaining, MAX_ANY_DOM_DEPTH)?;
            charge_any_map(self.budget, &obj, resolved.depth)?;
            return obj.deserialize_map(self.inner).map_err(de::Error::custom);
        }
        let plan = match resolved.target {
            Target::Message(msg_idx) => MapPlan {
                charge: MSG_BYTES,
                kind: MapKind::Message {
                    msg_idx,
                    next: Cell::new(Target::Ignore),
                },
                depth: resolved.depth,
            },
            Target::DynamicValue => MapPlan {
                charge: DYNAMIC_CONTAINER_BYTES,
                kind: MapKind::Retained {
                    val_target: Target::DynamicValue,
                    val_descend: 1,
                },
                depth: descend(resolved.depth, 1)?,
            },
            Target::DynamicStruct => MapPlan {
                charge: MSG_BYTES,
                kind: MapKind::Retained {
                    val_target: Target::DynamicValue,
                    val_descend: 1,
                },
                depth: resolved.depth,
            },
            Target::MapMsg(child) => MapPlan {
                charge: VALUE_BYTES,
                kind: MapKind::Retained {
                    val_target: self.budget.plan.target_for_message(child),
                    val_descend: 1,
                },
                depth: resolved.depth,
            },
            Target::MapScalar => MapPlan {
                charge: VALUE_BYTES,
                kind: MapKind::Retained {
                    val_target: Target::Scalar,
                    val_descend: 0,
                },
                depth: resolved.depth,
            },
            Target::Empty => MapPlan {
                charge: VALUE_BYTES,
                kind: MapKind::Ignore,
                depth: resolved.depth,
            },
            Target::Ignore => MapPlan {
                charge: 0,
                kind: MapKind::Ignore,
                depth: resolved.depth,
            },
            _ => MapPlan {
                charge: VALUE_BYTES,
                kind: MapKind::Ignore,
                depth: resolved.depth,
            },
        };
        self.budget.charge(plan.charge)?;
        self.inner.visit_map(BudgetMapAccess {
            inner: map,
            budget: self.budget,
            kind: plan.kind,
            depth: plan.depth,
        })
    }
}

fn charge_dom<E: de::Error>(remaining: &mut usize, bytes: usize) -> Result<(), E> {
    if bytes > *remaining {
        return Err(E::custom("JSON element memory limit exceeded"));
    }
    *remaining -= bytes;
    Ok(())
}

fn read_bounded_any_map<'de, A: MapAccess<'de>>(
    mut map: A,
    remaining: &mut usize,
    depth: u32,
) -> Result<serde_json::Map<String, serde_json::Value>, A::Error> {
    let next_depth = descend(depth, 1)?;
    let mut out = serde_json::Map::new();
    while let Some(key) = map.next_key::<String>()? {
        let entry_bytes = if out.is_empty() {
            JSON_LEAF_NODE_BYTES
        } else {
            JSON_MAP_ENTRY_BYTES
        };
        charge_dom(remaining, entry_bytes.saturating_add(key.len()))?;
        let val = map.next_value_seed(BoundedJsonValueSeed {
            remaining,
            depth: next_depth,
        })?;
        out.insert(key, val);
    }
    Ok(out)
}

struct BoundedJsonValueSeed<'a> {
    remaining: &'a mut usize,
    depth: u32,
}

impl<'de> DeserializeSeed<'de> for BoundedJsonValueSeed<'_> {
    type Value = serde_json::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        charge_dom(self.remaining, JSON_VALUE_BYTES)?;
        deserializer.deserialize_any(self)
    }
}

impl<'de> Visitor<'de> for BoundedJsonValueSeed<'_> {
    type Value = serde_json::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("any valid JSON value")
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Bool(v))
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Number(v.into()))
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        serde_json::Number::from_f64(v)
            .map(serde_json::Value::Number)
            .ok_or_else(|| E::custom("non-finite JSON float"))
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        charge_dom(self.remaining, v.len())?;
        Ok(serde_json::Value::String(v.to_owned()))
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        charge_dom(self.remaining, v.len())?;
        Ok(serde_json::Value::String(v))
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        Ok(serde_json::Value::Null)
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        let next_depth = descend(self.depth, 1)?;
        let mut items = Vec::new();
        while let Some(elem) = seq.next_element_seed(BoundedJsonValueSeed {
            remaining: self.remaining,
            depth: next_depth,
        })? {
            if items.is_empty() {
                charge_dom(self.remaining, JSON_VEC_INIT_OVERHEAD_BYTES)?;
            }
            items.push(elem);
        }
        Ok(serde_json::Value::Array(items))
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        read_bounded_any_map(map, self.remaining, self.depth).map(serde_json::Value::Object)
    }
}

fn charge_any_map<E: de::Error>(
    budget: &Budget<'_>,
    obj: &serde_json::Map<String, serde_json::Value>,
    depth: u32,
) -> Result<(), E> {
    budget.charge(MSG_BYTES)?;
    if obj.is_empty() {
        return Ok(());
    }
    let Some(serde_json::Value::String(type_url)) = obj.get("@type") else {
        return Ok(());
    };
    budget.charge(type_url.len())?;
    let Some(inner_idx) = resolve_any_type(budget.pool, type_url) else {
        return Ok(());
    };
    let inner_depth = descend(depth, 1)?;
    let inner_target = budget.plan.target_for_message(inner_idx);
    if inner_target.uses_any_value_wrapping() {
        if let Some(val) = obj.get("value") {
            charge_json_value(budget, inner_target, inner_depth, val)?;
        }
        return Ok(());
    }
    match inner_target {
        Target::Empty => budget.charge(VALUE_BYTES),
        Target::Message(msg_idx) => {
            charge_json_message_entries(budget, msg_idx, inner_depth, obj, true)
        }
        _ => Ok(()),
    }
}

fn charge_json_message_entries<E: de::Error>(
    budget: &Budget<'_>,
    msg_idx: MessageIndex,
    depth: u32,
    obj: &serde_json::Map<String, serde_json::Value>,
    skip_type_tag: bool,
) -> Result<(), E> {
    budget.charge(MSG_BYTES)?;
    for (key, val) in obj {
        if skip_type_tag && key == "@type" {
            continue;
        }
        let target = resolve_field(budget.pool, msg_idx, key);
        charge_json_value(budget, target, depth, val)?;
    }
    Ok(())
}

fn charge_json_value<E: de::Error>(
    budget: &Budget<'_>,
    target: Target,
    depth: u32,
    val: &serde_json::Value,
) -> Result<(), E> {
    let resolved = match target {
        Target::FieldMsg(child) => {
            let child_target = budget.plan.target_for_message(child);
            if val.is_null() {
                if matches!(child_target, Target::DynamicValue) {
                    descend(depth, 1)?;
                    return budget.charge_scalar(Target::DynamicValue);
                }
                return Ok(());
            }
            ResolvedValue {
                target: child_target,
                depth: descend(depth, 1)?,
            }
        }
        other => ResolvedValue {
            target: other,
            depth,
        },
    };
    let target = resolved.target;
    let depth = resolved.depth;
    match val {
        serde_json::Value::Null => {
            if !matches!(
                target,
                Target::ListScalar | Target::ListMsg(_) | Target::MapScalar | Target::MapMsg(_)
            ) {
                budget.charge_scalar(target)?;
            }
            Ok(())
        }
        serde_json::Value::Bool(_) | serde_json::Value::Number(_) => budget.charge_scalar(target),
        serde_json::Value::String(s) => budget.charge_str(target, s),
        serde_json::Value::Array(items) => {
            let plan = budget.seq_plan(target, depth)?;
            budget.charge(plan.charge)?;
            if matches!(plan.elem_target, Target::Ignore) {
                return Ok(());
            }
            for item in items {
                let item_depth = if plan.elem_descend > 0 {
                    descend(plan.elem_depth, plan.elem_descend)?
                } else {
                    plan.elem_depth
                };
                charge_json_value(budget, plan.elem_target, item_depth, item)?;
            }
            Ok(())
        }
        serde_json::Value::Object(map) => match target {
            Target::Any => charge_any_map(budget, map, depth),
            Target::Message(msg_idx) => {
                charge_json_message_entries(budget, msg_idx, depth, map, false)
            }
            Target::DynamicValue => {
                budget.charge(DYNAMIC_CONTAINER_BYTES)?;
                let map_depth = descend(depth, 1)?;
                for (k, v) in map {
                    budget.charge(MAP_ENTRY_BYTES.saturating_add(k.len()))?;
                    let val_depth = descend(map_depth, 1)?;
                    charge_json_value(budget, Target::DynamicValue, val_depth, v)?;
                }
                Ok(())
            }
            Target::DynamicStruct => {
                budget.charge(MSG_BYTES)?;
                for (k, v) in map {
                    budget.charge(MAP_ENTRY_BYTES.saturating_add(k.len()))?;
                    let val_depth = descend(depth, 1)?;
                    charge_json_value(budget, Target::DynamicValue, val_depth, v)?;
                }
                Ok(())
            }
            Target::MapMsg(child) => {
                budget.charge(VALUE_BYTES)?;
                let val_target = budget.plan.target_for_message(child);
                for (k, v) in map {
                    budget.charge(MAP_ENTRY_BYTES.saturating_add(k.len()))?;
                    let val_depth = descend(depth, 1)?;
                    charge_json_value(budget, val_target, val_depth, v)?;
                }
                Ok(())
            }
            Target::MapScalar => {
                budget.charge(VALUE_BYTES)?;
                for (k, v) in map {
                    budget.charge(MAP_ENTRY_BYTES.saturating_add(k.len()))?;
                    charge_json_value(budget, Target::Scalar, depth, v)?;
                }
                Ok(())
            }
            Target::Empty => budget.charge(VALUE_BYTES),
            Target::Ignore => Ok(()),
            _ => budget.charge(VALUE_BYTES),
        },
    }
}

struct BudgetSeed<'a, T> {
    seed: T,
    budget: &'a Budget<'a>,
    mode: Mode<'a>,
    descend_by: u32,
}

impl<'de, T: DeserializeSeed<'de>> DeserializeSeed<'de> for BudgetSeed<'_, T> {
    type Value = T::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        let mode = match self.mode {
            Mode::Value { target, depth } if self.descend_by > 0 => Mode::Value {
                target,
                depth: descend(depth, self.descend_by)?,
            },
            other => other,
        };
        self.seed.deserialize(BudgetDeserializer {
            inner: deserializer,
            budget: self.budget,
            mode,
        })
    }
}

struct BudgetSeqAccess<'a, A> {
    inner: A,
    budget: &'a Budget<'a>,
    elem_target: Target,
    elem_depth: u32,
    elem_descend: u32,
}

impl<'de, A: SeqAccess<'de>> SeqAccess<'de> for BudgetSeqAccess<'_, A> {
    type Error = A::Error;

    fn next_element_seed<T: DeserializeSeed<'de>>(
        &mut self,
        seed: T,
    ) -> Result<Option<T::Value>, Self::Error> {
        self.inner.next_element_seed(BudgetSeed {
            seed,
            budget: self.budget,
            mode: Mode::Value {
                target: self.elem_target,
                depth: self.elem_depth,
            },
            descend_by: self.elem_descend,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

enum MapKind {
    Message {
        msg_idx: MessageIndex,
        next: Cell<Target>,
    },
    Retained {
        val_target: Target,
        val_descend: u32,
    },
    Ignore,
}

struct BudgetMapAccess<'a, A> {
    inner: A,
    budget: &'a Budget<'a>,
    kind: MapKind,
    depth: u32,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for BudgetMapAccess<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let step = match &self.kind {
            MapKind::Message { msg_idx, next } => KeyStep {
                mode: Mode::MessageKey {
                    msg_idx: *msg_idx,
                    next,
                },
                charge_entry: false,
            },
            MapKind::Retained { .. } => KeyStep {
                mode: Mode::MapKey,
                charge_entry: true,
            },
            MapKind::Ignore => KeyStep {
                mode: Mode::IgnoredKey,
                charge_entry: false,
            },
        };
        let key = self.inner.next_key_seed(BudgetSeed {
            seed,
            budget: self.budget,
            mode: step.mode,
            descend_by: 0,
        })?;
        if key.is_some() && step.charge_entry {
            self.budget.charge(MAP_ENTRY_BYTES)?;
        }
        Ok(key)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let step = match &self.kind {
            MapKind::Message { next, .. } => ValueStep {
                target: next.get(),
                descend_by: 0,
            },
            MapKind::Retained {
                val_target,
                val_descend,
            } => ValueStep {
                target: *val_target,
                descend_by: *val_descend,
            },
            MapKind::Ignore => ValueStep {
                target: Target::Ignore,
                descend_by: 0,
            },
        };
        self.inner.next_value_seed(BudgetSeed {
            seed,
            budget: self.budget,
            mode: Mode::Value {
                target: step.target,
                depth: self.depth,
            },
            descend_by: step.descend_by,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use buffa_descriptor::generated::descriptor::field_descriptor_proto::{Label, Type};
    use buffa_descriptor::generated::descriptor::{
        DescriptorProto, EnumDescriptorProto, EnumValueDescriptorProto, FieldDescriptorProto,
        FileDescriptorProto, FileDescriptorSet, MessageOptions, OneofDescriptorProto,
    };

    fn field(
        name: &str,
        json_name: &str,
        number: i32,
        label: Label,
        ty: Type,
        type_name: Option<&str>,
        oneof_index: Option<i32>,
    ) -> FieldDescriptorProto {
        FieldDescriptorProto {
            name: Some(name.into()),
            json_name: Some(json_name.into()),
            number: Some(number),
            label: Some(label),
            r#type: Some(ty),
            type_name: type_name.map(str::to_owned),
            oneof_index,
            ..Default::default()
        }
    }

    fn opt(name: &str, number: i32, ty: Type, type_name: Option<&str>) -> FieldDescriptorProto {
        field(
            name,
            name,
            number,
            Label::LABEL_OPTIONAL,
            ty,
            type_name,
            None,
        )
    }

    fn rep(name: &str, number: i32, ty: Type, type_name: Option<&str>) -> FieldDescriptorProto {
        field(
            name,
            name,
            number,
            Label::LABEL_REPEATED,
            ty,
            type_name,
            None,
        )
    }

    fn proto_file(
        name: &str,
        package: &str,
        deps: &[&str],
        messages: Vec<DescriptorProto>,
        enums: Vec<EnumDescriptorProto>,
    ) -> FileDescriptorProto {
        FileDescriptorProto {
            name: Some(name.into()),
            package: Some(package.into()),
            syntax: Some("proto3".into()),
            dependency: deps.iter().map(|&d| d.into()).collect(),
            message_type: messages,
            enum_type: enums,
            ..Default::default()
        }
    }

    fn msg(name: &str, fields: Vec<FieldDescriptorProto>) -> DescriptorProto {
        DescriptorProto {
            name: Some(name.into()),
            field: fields,
            ..Default::default()
        }
    }

    fn test_pool() -> Arc<DescriptorPool> {
        let struct_msg = DescriptorProto {
            name: Some("Struct".into()),
            field: vec![rep(
                "fields",
                1,
                Type::TYPE_MESSAGE,
                Some(".google.protobuf.Struct.FieldsEntry"),
            )],
            nested_type: vec![DescriptorProto {
                name: Some("FieldsEntry".into()),
                field: vec![
                    opt("key", 1, Type::TYPE_STRING, None),
                    opt(
                        "value",
                        2,
                        Type::TYPE_MESSAGE,
                        Some(".google.protobuf.Value"),
                    ),
                ],
                options: MessageOptions {
                    map_entry: Some(true),
                    ..Default::default()
                }
                .into(),
                ..Default::default()
            }],
            ..Default::default()
        };
        let value_msg = DescriptorProto {
            name: Some("Value".into()),
            oneof_decl: vec![OneofDescriptorProto {
                name: Some("kind".into()),
                ..Default::default()
            }],
            field: vec![
                field(
                    "null_value",
                    "nullValue",
                    1,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_ENUM,
                    Some(".google.protobuf.NullValue"),
                    Some(0),
                ),
                field(
                    "number_value",
                    "numberValue",
                    2,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_DOUBLE,
                    None,
                    Some(0),
                ),
                field(
                    "string_value",
                    "stringValue",
                    3,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_STRING,
                    None,
                    Some(0),
                ),
                field(
                    "bool_value",
                    "boolValue",
                    4,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_BOOL,
                    None,
                    Some(0),
                ),
                field(
                    "struct_value",
                    "structValue",
                    5,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_MESSAGE,
                    Some(".google.protobuf.Struct"),
                    Some(0),
                ),
                field(
                    "list_value",
                    "listValue",
                    6,
                    Label::LABEL_OPTIONAL,
                    Type::TYPE_MESSAGE,
                    Some(".google.protobuf.ListValue"),
                    Some(0),
                ),
            ],
            ..Default::default()
        };
        let list_value_msg = msg(
            "ListValue",
            vec![rep(
                "values",
                1,
                Type::TYPE_MESSAGE,
                Some(".google.protobuf.Value"),
            )],
        );
        let null_enum = EnumDescriptorProto {
            name: Some("NullValue".into()),
            value: vec![EnumValueDescriptorProto {
                name: Some("NULL_VALUE".into()),
                number: Some(0),
                ..Default::default()
            }],
            ..Default::default()
        };

        let files = vec![
            proto_file(
                "google/protobuf/struct.proto",
                "google.protobuf",
                &[],
                vec![struct_msg, value_msg, list_value_msg],
                vec![null_enum],
            ),
            proto_file(
                "google/protobuf/field_mask.proto",
                "google.protobuf",
                &[],
                vec![msg(
                    "FieldMask",
                    vec![rep("paths", 1, Type::TYPE_STRING, None)],
                )],
                vec![],
            ),
            proto_file(
                "google/protobuf/any.proto",
                "google.protobuf",
                &[],
                vec![msg(
                    "Any",
                    vec![
                        field(
                            "type_url",
                            "typeUrl",
                            1,
                            Label::LABEL_OPTIONAL,
                            Type::TYPE_STRING,
                            None,
                            None,
                        ),
                        opt("value", 2, Type::TYPE_BYTES, None),
                    ],
                )],
                vec![],
            ),
            proto_file(
                "google/protobuf/wrappers.proto",
                "google.protobuf",
                &[],
                vec![msg(
                    "Int32Value",
                    vec![opt("value", 1, Type::TYPE_INT32, None)],
                )],
                vec![],
            ),
            proto_file(
                "google/protobuf/timestamp.proto",
                "google.protobuf",
                &[],
                vec![msg(
                    "Timestamp",
                    vec![
                        opt("seconds", 1, Type::TYPE_INT64, None),
                        opt("nanos", 2, Type::TYPE_INT32, None),
                    ],
                )],
                vec![],
            ),
            proto_file(
                "budget.proto",
                "test.v1",
                &[
                    "google/protobuf/struct.proto",
                    "google/protobuf/field_mask.proto",
                    "google/protobuf/any.proto",
                    "google/protobuf/wrappers.proto",
                    "google/protobuf/timestamp.proto",
                ],
                vec![
                    msg("Inner", vec![opt("id", 1, Type::TYPE_INT32, None)]),
                    msg(
                        "Recursive",
                        vec![opt(
                            "next",
                            1,
                            Type::TYPE_MESSAGE,
                            Some(".test.v1.Recursive"),
                        )],
                    ),
                    msg(
                        "MixedReq",
                        vec![
                            opt(
                                "at",
                                1,
                                Type::TYPE_MESSAGE,
                                Some(".google.protobuf.Timestamp"),
                            ),
                            opt("v", 2, Type::TYPE_MESSAGE, Some(".google.protobuf.Value")),
                            opt("s", 3, Type::TYPE_MESSAGE, Some(".google.protobuf.Struct")),
                            opt(
                                "mask",
                                4,
                                Type::TYPE_MESSAGE,
                                Some(".google.protobuf.FieldMask"),
                            ),
                            opt("a", 5, Type::TYPE_MESSAGE, Some(".google.protobuf.Any")),
                            rep(
                                "nums",
                                6,
                                Type::TYPE_MESSAGE,
                                Some(".google.protobuf.Int32Value"),
                            ),
                            rep("ids", 7, Type::TYPE_INT32, None),
                            rep("items", 8, Type::TYPE_MESSAGE, Some(".test.v1.Inner")),
                            opt("text", 9, Type::TYPE_STRING, None),
                        ],
                    ),
                ],
                vec![],
            ),
        ];

        Arc::new(
            DescriptorPool::new(FileDescriptorSet {
                file: files,
                ..Default::default()
            })
            .expect("valid test descriptor set"),
        )
    }

    fn repeat_joined(elem: &str, count: usize) -> String {
        let mut s = String::with_capacity(elem.len() * count + count);
        for i in 0..count {
            if i > 0 {
                s.push(',');
            }
            s.push_str(elem);
        }
        s
    }

    fn struct_entries(count: usize) -> String {
        let mut s = String::with_capacity(count * 12 + 16);
        s.push_str(r#"{"s":{"#);
        for i in 0..count {
            if i > 0 {
                s.push(',');
            }
            s.push('"');
            s.push_str(&i.to_string());
            s.push_str(r#"":{}"#);
        }
        s.push_str("}}");
        s
    }

    fn nested_struct(depth: usize) -> String {
        let mut s = String::from(r#"{"s":"#);
        for _ in 0..depth.saturating_sub(1) {
            s.push_str(r#"{"a":"#);
        }
        s.push_str("{}");
        for _ in 0..depth.saturating_sub(1) {
            s.push('}');
        }
        s.push('}');
        s
    }

    fn nested_any(depth: usize) -> String {
        let mut s = String::from("{");
        for _ in 0..depth {
            s.push_str(r#""a":{"@type":"type.googleapis.com/test.v1.MixedReq","#);
        }
        s.push_str(r#""text":"ok""#);
        for _ in 0..depth {
            s.push('}');
        }
        s.push('}');
        s
    }

    fn nested_recursive(depth: usize) -> String {
        let mut s = String::new();
        for _ in 0..depth {
            s.push_str(r#"{"next":"#);
        }
        s.push_str("{}");
        for _ in 0..depth {
            s.push('}');
        }
        s
    }

    /// Expected values: per-field memory budget matches buffa::DEFAULT_ELEMENT_MEMORY_LIMIT (32 MiB) without penalizing unrelated fields, and protobuf recursion matches buffa::RECURSION_LIMIT (100).
    #[test]
    fn decode_json_bounded_enforces_memory_and_recursion_limits() {
        let pool = test_pool();
        let plan = JsonPlan::new(&pool);
        let mixed = pool.message_index("test.v1.MixedReq").expect("MixedReq");
        let recursive = pool.message_index("test.v1.Recursive").expect("Recursive");

        let value_lists = format!(r#"{{"v":[{}]}}"#, repeat_joined("[]", 25_000));
        let value_scalars = format!(r#"{{"v":[{}]}}"#, repeat_joined("0", 45_000));
        let value_nulls = format!(r#"{{"v":[{}]}}"#, repeat_joined("null", 45_000));
        let struct_many = struct_entries(20_000);
        let mask_many = format!(r#"{{"mask":"{}"}}"#, repeat_joined("a", 450_000));
        let any_lists = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/google.protobuf.Value","value":[{}]}}}}"#,
            repeat_joined("[]", 25_000)
        );
        let wrapper_many = format!(r#"{{"nums":[{}]}}"#, repeat_joined("0", 45_000));
        let repeated_items = format!(r#"{{"items":[{}]}}"#, repeat_joined(r#"{"id":1}"#, 40_000));
        let many_ids_with_wkts = format!(
            r#"{{"at":"2026-01-01T00:00:00Z","ids":[{}]}}"#,
            repeat_joined("1", 60_000)
        );
        let ids_over_budget = format!(r#"{{"ids":[{}]}}"#, repeat_joined("1", 550_000));
        let comma_string_with_mask_schema =
            format!(r#"{{"text":"{}"}}"#, repeat_joined("a", 450_000));
        let unknown_huge = format!(
            r#"{{"ids":[1],"unknown":[{}]}}"#,
            repeat_joined("[]", 40_000)
        );
        let value_depth_50 = format!(r#"{{"v":{}{}}}"#, "[".repeat(50), "]".repeat(50));
        let value_depth_51 = format!(r#"{{"v":{}{}}}"#, "[".repeat(51), "]".repeat(51));
        let struct_depth_50 = nested_struct(50);
        let struct_depth_51 = nested_struct(51);
        let any_depth_50 = nested_any(50);
        let any_depth_51 = nested_any(51);
        let any_recursive_51 = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Recursive","next":{}}}}}"#,
            nested_recursive(50)
        );
        let any_recursive_98 = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Recursive","next":{}}}}}"#,
            nested_recursive(97)
        );
        let any_recursive_99 = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Recursive","next":{}}}}}"#,
            nested_recursive(98)
        );
        let any_comma_string = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.MixedReq","text":"{}"}}}}"#,
            repeat_joined("a", 450_000)
        );
        let any_field_mask_over_budget = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/google.protobuf.FieldMask","value":"{}"}}}}"#,
            repeat_joined("a", 450_000)
        );
        let rec_depth_100 = nested_recursive(100);
        let rec_depth_101 = nested_recursive(101);

        struct Case<'a> {
            name: &'static str,
            msg: MessageIndex,
            json: &'a str,
            want_ok: bool,
            check_round_trip: bool,
        }
        let cases = [
            Case {
                name: "small Value payload succeeds",
                msg: mixed,
                json: r#"{"v":[[],1,"ok",{"a":true},null]}"#,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Value list amplification above 32 MiB budget is rejected",
                msg: mixed,
                json: &value_lists,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Value scalar array above 32 MiB budget is rejected",
                msg: mixed,
                json: &value_scalars,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Value null array above 32 MiB budget is rejected",
                msg: mixed,
                json: &value_nulls,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Struct amplification above 32 MiB budget is rejected",
                msg: mixed,
                json: &struct_many,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "FieldMask comma amplification above 32 MiB budget is rejected",
                msg: mixed,
                json: &mask_many,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Any wrapping Value amplification is rejected",
                msg: mixed,
                json: &any_lists,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "repeated Int32Value wrapper amplification is rejected",
                msg: mixed,
                json: &wrapper_many,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "repeated message above 32 MiB budget is rejected",
                msg: mixed,
                json: &repeated_items,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "repeated int32 alongside Timestamp and Value stays within budget",
                msg: mixed,
                json: &many_ids_with_wkts,
                want_ok: true,
                check_round_trip: false,
            },
            Case {
                name: "repeated int32 above 32 MiB budget is rejected",
                msg: mixed,
                json: &ids_over_budget,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "comma-heavy string alongside FieldMask stays within budget",
                msg: mixed,
                json: &comma_string_with_mask_schema,
                want_ok: true,
                check_round_trip: false,
            },
            Case {
                name: "large unknown field is ignored without exhausting budget",
                msg: mixed,
                json: &unknown_huge,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Value list at protobuf depth 100 succeeds and round trips",
                msg: mixed,
                json: &value_depth_50,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Value list at protobuf depth 102 is rejected",
                msg: mixed,
                json: &value_depth_51,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Struct at protobuf depth 99 succeeds and round trips",
                msg: mixed,
                json: &struct_depth_50,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Struct at protobuf depth 101 is rejected",
                msg: mixed,
                json: &struct_depth_51,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Any at protobuf depth 100 succeeds and round trips",
                msg: mixed,
                json: &any_depth_50,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Any at protobuf depth 102 is rejected",
                msg: mixed,
                json: &any_depth_51,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Any wrapping 51-level Recursive succeeds and round trips",
                msg: mixed,
                json: &any_recursive_51,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Any wrapping 98-level Recursive at total protobuf depth 100 succeeds and round trips",
                msg: mixed,
                json: &any_recursive_98,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Any wrapping 99-level Recursive at total protobuf depth 101 is rejected",
                msg: mixed,
                json: &any_recursive_99,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Any wrapping comma-heavy plain string succeeds",
                msg: mixed,
                json: &any_comma_string,
                want_ok: true,
                check_round_trip: false,
            },
            Case {
                name: "Any wrapping comma-heavy FieldMask above 32 MiB budget is rejected",
                msg: mixed,
                json: &any_field_mask_over_budget,
                want_ok: false,
                check_round_trip: false,
            },
            Case {
                name: "Recursive message at depth 100 succeeds and round trips",
                msg: recursive,
                json: &rec_depth_100,
                want_ok: true,
                check_round_trip: true,
            },
            Case {
                name: "Recursive message at depth 101 is rejected",
                msg: recursive,
                json: &rec_depth_101,
                want_ok: false,
                check_round_trip: false,
            },
        ];

        for case in cases {
            let res = decode_json_bounded(
                Arc::clone(&pool),
                &plan,
                case.msg,
                case.json,
                buffa::DEFAULT_ELEMENT_MEMORY_LIMIT,
            );
            assert_eq!(
                res.is_ok(),
                case.want_ok,
                "{}: got {:?}",
                case.name,
                res.err()
            );
            if case.check_round_trip
                && let Ok(msg) = res
            {
                let wire = msg.encode_to_vec();
                let opts = buffa::DecodeOptions::new().with_element_memory_limit(usize::MAX);
                let decoded =
                    DynamicMessage::decode_with_options(Arc::clone(&pool), case.msg, &wire, &opts)
                        .unwrap_or_else(|e| {
                            panic!("{}: decode_with_options failed: {e}", case.name)
                        });
                decoded
                    .to_json()
                    .unwrap_or_else(|e| panic!("{}: to_json failed: {e}", case.name));
            }
        }
    }

    fn nested_one_entry_object(depth: usize) -> String {
        let mut s = String::with_capacity(depth * 5 + 1);
        for _ in 0..depth {
            s.push_str(r#"{"":"#);
        }
        s.push('0');
        for _ in 0..depth {
            s.push('}');
        }
        s
    }

    fn nested_one_element_array(depth: usize) -> String {
        let mut s = String::with_capacity(depth * 2 + 1);
        for _ in 0..depth {
            s.push('[');
        }
        s.push('0');
        for _ in 0..depth {
            s.push(']');
        }
        s
    }

    #[test]
    fn any_dom_budget_charges_btreemap_leaf_and_vec_initial_capacity() {
        let pool = test_pool();
        let plan = JsonPlan::new(&pool);
        let mixed = pool.message_index("test.v1.MixedReq").expect("MixedReq");

        let small_nested_obj = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Inner","x":{}}}}}"#,
            nested_one_entry_object(10)
        );
        let small_nested_arr = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Inner","x":{}}}}}"#,
            nested_one_element_array(10)
        );
        // 60,000 1-entry BTreeMaps allocate ~38.4 MiB of leaf nodes (> 32 MiB budget)
        // at depth 102 (< MAX_ANY_DOM_DEPTH = 128).
        let nested_objs_over_budget = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Inner","x":[{}]}}}}"#,
            repeat_joined(&nested_one_entry_object(100), 600)
        );
        // 300,000 1-element Vecs allocate ~38.4 MiB of capacity-4 buffers (> 32 MiB budget)
        // at depth 102 (< MAX_ANY_DOM_DEPTH = 128).
        let nested_arrs_over_budget = format!(
            r#"{{"a":{{"@type":"type.googleapis.com/test.v1.Inner","x":[{}]}}}}"#,
            repeat_joined(&nested_one_element_array(100), 3_000)
        );

        struct Case<'a> {
            name: &'static str,
            json: &'a str,
            want_ok: bool,
        }
        let cases = [
            Case {
                name: "small nested 1-entry Any objects succeed",
                json: &small_nested_obj,
                want_ok: true,
            },
            Case {
                name: "small nested 1-element Any arrays succeed",
                json: &small_nested_arr,
                want_ok: true,
            },
            Case {
                name: "nested 1-entry Any objects exceeding 32 MiB BTreeMap leaf budget fail",
                json: &nested_objs_over_budget,
                want_ok: false,
            },
            Case {
                name: "nested 1-element Any arrays exceeding 32 MiB Vec capacity budget fail",
                json: &nested_arrs_over_budget,
                want_ok: false,
            },
        ];

        for case in cases {
            let res = decode_json_bounded(
                Arc::clone(&pool),
                &plan,
                mixed,
                case.json,
                buffa::DEFAULT_ELEMENT_MEMORY_LIMIT,
            );
            if case.want_ok {
                assert!(res.is_ok(), "{}: got {:?}", case.name, res.err());
            } else {
                let err = res.expect_err(case.name).to_string();
                assert!(
                    err.contains("JSON element memory limit exceeded"),
                    "{}: unexpected error {err}",
                    case.name
                );
            }
        }
    }
}
