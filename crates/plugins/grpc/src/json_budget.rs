//! Single-pass memory budget for reflective Connect JSON decoding with `buffa-descriptor`.

use std::cell::Cell;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;

use buffa_descriptor::{
    DescriptorPool, DynamicMessage, DynamicMessageSeed, FieldKind, MessageIndex, SingularKind,
};
use serde::de::{self, DeserializeSeed, Deserializer, MapAccess, SeqAccess, Visitor};

// Peak heap charges derived from buffa-descriptor 0.9.2 DynamicMessage layouts on 64-bit targets:
// - Value is 64 B (Vec doubling peaks at 128 B).
// - Each non-empty DynamicMessage allocates a BTreeMap<u32, Value> LeafNode (760 B).
// - MapValue::from_entries holds two Vec<(MapKey, Value)> buffers during dedup (2 * 88 B = 176 B).
// - FieldMask splits one JSON string on ',' into Value::String (64 B) plus a small String heap allocation (~16 B).
const VALUE_BYTES: usize = 64;
const LEAF_NODE_BYTES: usize = 760;
const MSG_BYTES: usize = LEAF_NODE_BYTES + VALUE_BYTES * 2;
const DYNAMIC_CONTAINER_BYTES: usize = LEAF_NODE_BYTES * 2 + VALUE_BYTES * 2;
const MAP_ENTRY_BYTES: usize = 176;
const FIELD_MASK_SEGMENT_BYTES: usize = 80;

/// Per-token memory charges precomputed from the input message schema.
#[derive(Clone, Copy)]
pub(crate) struct JsonCosts {
    object: usize,
    array: usize,
    scalar: usize,
    count_commas: bool,
}

impl JsonCosts {
    /// Inspects every message reachable from `root` to select tight per-token memory charges.
    pub(crate) fn for_message(pool: &DescriptorPool, root: MessageIndex) -> Self {
        let mut has_value = false;
        let mut has_scalar_wkt = false;
        let mut has_field_mask = false;

        let mut visited = HashSet::new();
        let mut stack = vec![root];
        while let Some(idx) = stack.pop() {
            if !visited.insert(idx) {
                continue;
            }
            let md = pool.message(idx);
            match md.full_name() {
                "google.protobuf.Any" => {
                    return Self {
                        object: DYNAMIC_CONTAINER_BYTES,
                        array: DYNAMIC_CONTAINER_BYTES,
                        scalar: MSG_BYTES,
                        count_commas: true,
                    };
                }
                "google.protobuf.Value"
                | "google.protobuf.ListValue"
                | "google.protobuf.Struct" => {
                    has_value = true;
                    has_scalar_wkt = true;
                }
                "google.protobuf.FieldMask" => {
                    has_field_mask = true;
                    has_scalar_wkt = true;
                }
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
                | "google.protobuf.BytesValue" => {
                    has_scalar_wkt = true;
                }
                _ => {}
            }

            let mut push_kind = |kind: FieldKind| match kind {
                FieldKind::Singular(SingularKind::Message(child))
                | FieldKind::List(SingularKind::Message(child))
                | FieldKind::Map {
                    value: SingularKind::Message(child),
                    ..
                } => stack.push(child),
                _ => {}
            };
            for field in md.fields() {
                push_kind(field.kind());
            }
            for ext in pool.extensions_of(idx) {
                push_kind(ext.field().kind());
            }
        }

        Self {
            object: if has_value {
                DYNAMIC_CONTAINER_BYTES
            } else {
                MSG_BYTES
            },
            array: if has_value {
                DYNAMIC_CONTAINER_BYTES
            } else {
                VALUE_BYTES
            },
            scalar: if has_scalar_wkt {
                MSG_BYTES
            } else {
                VALUE_BYTES
            },
            count_commas: has_field_mask,
        }
    }
}

/// Decodes one Connect JSON message while bounding estimated `DynamicMessage` memory to `limit` bytes.
pub(crate) fn decode_json_bounded(
    pool: Arc<DescriptorPool>,
    msg_idx: MessageIndex,
    json: &str,
    costs: JsonCosts,
    limit: usize,
) -> Result<DynamicMessage, serde_json::Error> {
    let mut de = serde_json::Deserializer::from_str(json);
    let budget = Budget {
        remaining: Cell::new(limit),
        costs,
    };
    let msg = DynamicMessageSeed::new(pool, msg_idx)
        .ignore_unknown_fields(true)
        .deserialize(BudgetDeserializer::value(&mut de, &budget))?;
    de.end()?;
    Ok(msg)
}

struct Budget {
    remaining: Cell<usize>,
    costs: JsonCosts,
}

impl Budget {
    fn charge<E: de::Error>(&self, bytes: usize) -> Result<(), E> {
        let rem = self.remaining.get();
        if bytes > rem {
            return Err(E::custom("JSON element memory limit exceeded"));
        }
        self.remaining.set(rem - bytes);
        Ok(())
    }

    fn charge_scalar<E: de::Error>(&self, is_key: bool) -> Result<(), E> {
        if is_key {
            Ok(())
        } else {
            self.charge(self.costs.scalar)
        }
    }

    fn charge_str<E: de::Error>(&self, s: &str, is_key: bool) -> Result<(), E> {
        if is_key {
            return self.charge(s.len());
        }
        let commas = if self.costs.count_commas {
            s.as_bytes()
                .iter()
                .filter(|&&b| b == b',')
                .count()
                .saturating_mul(FIELD_MASK_SEGMENT_BYTES)
        } else {
            0
        };
        self.charge(
            self.costs
                .scalar
                .saturating_add(s.len())
                .saturating_add(commas),
        )
    }
}

struct BudgetDeserializer<'a, D> {
    inner: D,
    budget: &'a Budget,
    is_key: bool,
}

impl<'a, D> BudgetDeserializer<'a, D> {
    fn value(inner: D, budget: &'a Budget) -> Self {
        Self {
            inner,
            budget,
            is_key: false,
        }
    }

    fn wrap<V>(&self, inner: V) -> BudgetVisitor<'a, V> {
        BudgetVisitor {
            inner,
            budget: self.budget,
            is_key: self.is_key,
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
    budget: &'a Budget,
    is_key: bool,
}

impl<'de, V: Visitor<'de>> Visitor<'de> for BudgetVisitor<'_, V> {
    type Value = V::Value;

    fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        self.inner.expecting(formatter)
    }

    fn visit_bool<E: de::Error>(self, v: bool) -> Result<Self::Value, E> {
        self.budget.charge_scalar(self.is_key)?;
        self.inner.visit_bool(v)
    }

    fn visit_i64<E: de::Error>(self, v: i64) -> Result<Self::Value, E> {
        self.budget.charge_scalar(self.is_key)?;
        self.inner.visit_i64(v)
    }

    fn visit_u64<E: de::Error>(self, v: u64) -> Result<Self::Value, E> {
        self.budget.charge_scalar(self.is_key)?;
        self.inner.visit_u64(v)
    }

    fn visit_f64<E: de::Error>(self, v: f64) -> Result<Self::Value, E> {
        self.budget.charge_scalar(self.is_key)?;
        self.inner.visit_f64(v)
    }

    fn visit_str<E: de::Error>(self, v: &str) -> Result<Self::Value, E> {
        self.budget.charge_str(v, self.is_key)?;
        self.inner.visit_str(v)
    }

    fn visit_borrowed_str<E: de::Error>(self, v: &'de str) -> Result<Self::Value, E> {
        self.budget.charge_str(v, self.is_key)?;
        self.inner.visit_borrowed_str(v)
    }

    fn visit_string<E: de::Error>(self, v: String) -> Result<Self::Value, E> {
        self.budget.charge_str(&v, self.is_key)?;
        self.inner.visit_string(v)
    }

    fn visit_none<E: de::Error>(self) -> Result<Self::Value, E> {
        self.inner.visit_none()
    }

    fn visit_some<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.inner
            .visit_some(BudgetDeserializer::value(deserializer, self.budget))
    }

    fn visit_unit<E: de::Error>(self) -> Result<Self::Value, E> {
        self.budget.charge_scalar(self.is_key)?;
        self.inner.visit_unit()
    }

    fn visit_seq<A: SeqAccess<'de>>(self, seq: A) -> Result<Self::Value, A::Error> {
        self.budget.charge(self.budget.costs.array)?;
        self.inner.visit_seq(BudgetSeqAccess {
            inner: seq,
            budget: self.budget,
        })
    }

    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
        self.budget.charge(self.budget.costs.object)?;
        self.inner.visit_map(BudgetMapAccess {
            inner: map,
            budget: self.budget,
        })
    }
}

struct BudgetSeed<'a, T> {
    seed: T,
    budget: &'a Budget,
    is_key: bool,
}

impl<'de, T: DeserializeSeed<'de>> DeserializeSeed<'de> for BudgetSeed<'_, T> {
    type Value = T::Value;

    fn deserialize<D: Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        self.seed.deserialize(BudgetDeserializer {
            inner: deserializer,
            budget: self.budget,
            is_key: self.is_key,
        })
    }
}

struct BudgetSeqAccess<'a, A> {
    inner: A,
    budget: &'a Budget,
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
            is_key: false,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}

struct BudgetMapAccess<'a, A> {
    inner: A,
    budget: &'a Budget,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for BudgetMapAccess<'_, A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, Self::Error> {
        let key = self.inner.next_key_seed(BudgetSeed {
            seed,
            budget: self.budget,
            is_key: true,
        })?;
        if key.is_some() {
            self.budget.charge(MAP_ENTRY_BYTES)?;
        }
        Ok(key)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(
        &mut self,
        seed: V,
    ) -> Result<V::Value, Self::Error> {
        self.inner.next_value_seed(BudgetSeed {
            seed,
            budget: self.budget,
            is_key: false,
        })
    }

    fn size_hint(&self) -> Option<usize> {
        self.inner.size_hint()
    }
}
