//! Single-pass memory and recursion budget for reflective Connect JSON decoding with `buffa-descriptor`.

use std::cell::Cell;
use std::fmt;
use std::sync::Arc;

use buffa_descriptor::{
    DescriptorPool, DynamicMessage, DynamicMessageSeed, FieldKind, MessageIndex, SingularKind,
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

// Heap charges derived from buffa-descriptor 0.9.2 DynamicMessage layouts on 64-bit targets:
// - Value is 64 B (Vec doubling stays within a 2x factor, matching buffa's binary element limit).
// - Each non-empty DynamicMessage allocates a BTreeMap<u32, Value> LeafNode (760 B).
// - MapValue::from_entries holds two Vec<(MapKey, Value)> buffers during dedup (2 * 88 B = 176 B).
// - FieldMask splits one JSON string on ',' into Value::String (64 B) plus a small String heap allocation (~16 B).
const VALUE_BYTES: usize = 64;
const LEAF_NODE_BYTES: usize = 760;
const MSG_BYTES: usize = LEAF_NODE_BYTES + VALUE_BYTES;
const DYNAMIC_CONTAINER_BYTES: usize = LEAF_NODE_BYTES * 2 + VALUE_BYTES;
const MAP_ENTRY_BYTES: usize = 176;
const FIELD_MASK_SEGMENT_BYTES: usize = 80;

/// Decodes one Connect JSON message while bounding estimated `DynamicMessage` memory to `limit` bytes and protobuf nesting to `buffa::RECURSION_LIMIT`.
pub(crate) fn decode_json_bounded(
    pool: Arc<DescriptorPool>,
    msg_idx: MessageIndex,
    json: &str,
    limit: usize,
) -> Result<DynamicMessage, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(json);
    let budget = Budget {
        pool: &pool,
        remaining: Cell::new(limit),
    };
    let target = Target::for_message(&pool, msg_idx);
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
    AnyInner,
    Ignore,
}

impl Target {
    fn for_message(pool: &DescriptorPool, idx: MessageIndex) -> Self {
        match pool.message(idx).full_name() {
            "google.protobuf.Value" => Self::DynamicValue,
            "google.protobuf.ListValue" => Self::DynamicList,
            "google.protobuf.Struct" => Self::DynamicStruct,
            "google.protobuf.FieldMask" => Self::FieldMask,
            "google.protobuf.Any" => Self::Any,
            "google.protobuf.Empty" => Self::Empty,
            "google.protobuf.Timestamp"
            | "google.protobuf.Duration"
            | "google.protobuf.DoubleValue"
            | "google.protobuf.FloatValue"
            | "google.protobuf.Int64Value"
            | "google.protobuf.UInt64Value"
            | "google.protobuf.Int32Value"
            | "google.protobuf.UInt32Value"
            | "google.protobuf.BoolValue"
            | "google.protobuf.StringValue"
            | "google.protobuf.BytesValue" => Self::ScalarWkt,
            _ => Self::Message(idx),
        }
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

fn descend<E: de::Error>(depth: u32, levels: u32) -> Result<u32, E> {
    depth
        .checked_sub(levels)
        .ok_or_else(|| E::custom("JSON recursion limit exceeded"))
}

struct Budget<'a> {
    pool: &'a DescriptorPool,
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
            Target::DynamicValue | Target::AnyInner | Target::ScalarWkt | Target::FieldMask => {
                MSG_BYTES
            }
            Target::Ignore => 0,
            _ => VALUE_BYTES,
        };
        self.charge(cost)
    }

    fn charge_str<E: de::Error>(&self, target: Target, s: &str) -> Result<(), E> {
        let (base, count_commas) = match target {
            Target::FieldMask | Target::AnyInner => (MSG_BYTES, true),
            Target::DynamicValue | Target::ScalarWkt => (MSG_BYTES, false),
            Target::Ignore => return Ok(()),
            _ => (VALUE_BYTES, false),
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
    /// Key of a map, `Struct`, or `Any` object whose key string is retained.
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
        deserialize_f32,
        deserialize_str,
        deserialize_string,
        deserialize_option,
        deserialize_seq,
        deserialize_map,
    );

    serde::forward_to_deserialize_any! {
        bool i8 i16 i32 i64 i128 u8 u16 u32 u64 u128 f64 char bytes byte_buf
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
    fn resolve_value<E: de::Error>(&self) -> Result<(Target, u32), E> {
        match self.mode {
            Mode::Value {
                target: Target::FieldMsg(child),
                depth,
            } => Ok((
                Target::for_message(self.budget.pool, child),
                descend(depth, 1)?,
            )),
            Mode::Value { target, depth } => Ok((target, depth)),
            Mode::MessageKey { .. } | Mode::MapKey | Mode::IgnoredKey => Ok((Target::Ignore, 0)),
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
                let (target, _) = self.resolve_value()?;
                self.budget.charge_str(target, s)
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
        let (target, _) = self.resolve_value()?;
        self.budget.charge_scalar(target)?;
        self.inner.visit_bool(v)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        let (target, _) = self.resolve_value()?;
        self.budget.charge_scalar(target)?;
        self.inner.visit_i64(v)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        let (target, _) = self.resolve_value()?;
        self.budget.charge_scalar(target)?;
        self.inner.visit_u64(v)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        let (target, _) = self.resolve_value()?;
        self.budget.charge_scalar(target)?;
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
                target: Target::for_message(self.budget.pool, child),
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
        let (target, _) = self.resolve_value()?;
        // JSON null on a repeated or map field leaves the field unset.
        if !matches!(
            target,
            Target::ListScalar | Target::ListMsg(_) | Target::MapScalar | Target::MapMsg(_)
        ) {
            self.budget.charge_scalar(target)?;
        }
        self.inner.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        let (target, depth) = self.resolve_value()?;
        let (charge, elem_target, elem_depth, elem_descend) = match target {
            Target::DynamicValue => (
                DYNAMIC_CONTAINER_BYTES,
                Target::DynamicValue,
                descend(depth, 1)?,
                1,
            ),
            Target::DynamicList => (MSG_BYTES, Target::DynamicValue, depth, 1),
            Target::AnyInner => (
                DYNAMIC_CONTAINER_BYTES,
                Target::AnyInner,
                descend(depth, 2)?,
                0,
            ),
            Target::ListMsg(child) => (
                VALUE_BYTES,
                Target::for_message(self.budget.pool, child),
                depth,
                1,
            ),
            Target::ListScalar => (VALUE_BYTES, Target::Scalar, depth, 0),
            Target::Ignore => (0, Target::Ignore, depth, 0),
            _ => (VALUE_BYTES, Target::Scalar, depth, 0),
        };
        self.budget.charge(charge)?;
        self.inner.visit_seq(BudgetSeqAccess {
            inner: seq,
            budget: self.budget,
            elem_target,
            elem_depth,
            elem_descend,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        let (target, depth) = self.resolve_value()?;
        let (charge, kind, map_depth) = match target {
            Target::Message(msg_idx) => (
                MSG_BYTES,
                MapKind::Message {
                    msg_idx,
                    next: Cell::new(Target::Ignore),
                },
                depth,
            ),
            Target::DynamicValue => (
                DYNAMIC_CONTAINER_BYTES,
                MapKind::Retained {
                    val_target: Target::DynamicValue,
                    val_descend: 1,
                },
                descend(depth, 1)?,
            ),
            Target::DynamicStruct => (
                MSG_BYTES,
                MapKind::Retained {
                    val_target: Target::DynamicValue,
                    val_descend: 1,
                },
                depth,
            ),
            Target::Any => (
                DYNAMIC_CONTAINER_BYTES,
                MapKind::Retained {
                    val_target: Target::AnyInner,
                    val_descend: 0,
                },
                descend(depth, 1)?,
            ),
            Target::AnyInner => (
                DYNAMIC_CONTAINER_BYTES,
                MapKind::Retained {
                    val_target: Target::AnyInner,
                    val_descend: 0,
                },
                descend(depth, 2)?,
            ),
            Target::MapMsg(child) => (
                VALUE_BYTES,
                MapKind::Retained {
                    val_target: Target::for_message(self.budget.pool, child),
                    val_descend: 1,
                },
                depth,
            ),
            Target::MapScalar => (
                VALUE_BYTES,
                MapKind::Retained {
                    val_target: Target::Scalar,
                    val_descend: 0,
                },
                depth,
            ),
            Target::Empty => (VALUE_BYTES, MapKind::Ignore, depth),
            Target::Ignore => (0, MapKind::Ignore, depth),
            _ => (VALUE_BYTES, MapKind::Ignore, depth),
        };
        self.budget.charge(charge)?;
        self.inner.visit_map(BudgetMapAccess {
            inner: map,
            budget: self.budget,
            kind,
            depth: map_depth,
        })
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
        let (mode, charge_entry) = match &self.kind {
            MapKind::Message { msg_idx, next } => (
                Mode::MessageKey {
                    msg_idx: *msg_idx,
                    next,
                },
                false,
            ),
            MapKind::Retained { .. } => (Mode::MapKey, true),
            MapKind::Ignore => (Mode::IgnoredKey, false),
        };
        let key = self.inner.next_key_seed(BudgetSeed {
            seed,
            budget: self.budget,
            mode,
            descend_by: 0,
        })?;
        if key.is_some() && charge_entry {
            self.budget.charge(MAP_ENTRY_BYTES)?;
        }
        Ok(key)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        let (target, descend_by) = match &self.kind {
            MapKind::Message { next, .. } => (next.get(), 0),
            MapKind::Retained {
                val_target,
                val_descend,
            } => (*val_target, *val_descend),
            MapKind::Ignore => (Target::Ignore, 0),
        };
        self.inner.next_value_seed(BudgetSeed {
            seed,
            budget: self.budget,
            mode: Mode::Value {
                target,
                depth: self.depth,
            },
            descend_by,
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
}
