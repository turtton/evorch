//! Transitional readers for the previous build's ordinary run snapshots.

use super::RunRestoreDescriptor;
use crate::quiesce::RecoveryRecipe;
use serde::de::{
    DeserializeSeed, IntoDeserializer, MapAccess, Visitor, value::MapAccessDeserializer,
};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

// Previous builds wrote these keys as null even on non-Team runs. Accept only
// that marker so ordinary saved snapshots can resume across this update. The
// strict derived reader still checks every other field. Revisit this exception
// when reviewing the on-disk formats before v1.
macro_rules! read_legacy_null {
    ($ty:ty, $key:literal) => {
        impl Serialize for $ty {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                Self::serialize(self, serializer)
            }
        }

        impl<'de> Deserialize<'de> for $ty {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                struct Read;
                impl<'de> Visitor<'de> for Read {
                    type Value = $ty;

                    fn expecting(
                        &self,
                        formatter: &mut std::fmt::Formatter<'_>,
                    ) -> std::fmt::Result {
                        formatter.write_str("a saved recovery record")
                    }

                    fn visit_map<A: MapAccess<'de>>(self, map: A) -> Result<Self::Value, A::Error> {
                        <$ty>::deserialize(MapAccessDeserializer::new(DropNull {
                            map,
                            key: $key,
                            seen: false,
                        }))
                    }
                }
                deserializer.deserialize_map(Read)
            }
        }
    };
}

read_legacy_null!(RunRestoreDescriptor, "renewable_team");
read_legacy_null!(RecoveryRecipe, "team");

struct DropNull<A> {
    map: A,
    key: &'static str,
    seen: bool,
}

impl<'de, A: MapAccess<'de>> MapAccess<'de> for DropNull<A> {
    type Error = A::Error;

    fn next_key_seed<K: DeserializeSeed<'de>>(
        &mut self,
        seed: K,
    ) -> Result<Option<K::Value>, A::Error> {
        use serde::de::Error as _;
        while let Some(key) = self.map.next_key::<String>()? {
            if key != self.key {
                return seed.deserialize(key.into_deserializer()).map(Some);
            }
            if std::mem::replace(&mut self.seen, true) {
                return Err(A::Error::duplicate_field(self.key));
            }
            self.map.next_value::<()>().map_err(|error| {
                A::Error::custom(format!(
                    "{}: Team runs cannot be restored ({error})",
                    self.key
                ))
            })?;
        }
        Ok(None)
    }

    fn next_value_seed<V: DeserializeSeed<'de>>(&mut self, seed: V) -> Result<V::Value, A::Error> {
        self.map.next_value_seed(seed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    #[test]
    fn recipe_accepts_only_the_old_null_marker_without_writing_it() {
        let clean = json!({"settings_reference":"evorch/core/current/v1",
            "policy":{"owner":"core_owned"},"goal_id":null,"lane":null,"descriptor":null});
        let plain: RecoveryRecipe = serde_json::from_value(clean.clone()).unwrap();
        let mut old = clean.clone();
        old["team"] = Value::Null;
        assert_eq!(
            serde_json::from_value::<RecoveryRecipe>(old.clone()).unwrap(),
            plain
        );
        assert_eq!(serde_json::to_value(plain).unwrap(), clean);
        old["team"] = json!({"team_id":"legacy", "coordinator_run_id":"run-1"});
        let error = serde_json::from_value::<RecoveryRecipe>(old).unwrap_err();
        assert!(error.to_string().contains("Team runs cannot be restored"));
        let mut unknown = clean;
        unknown["teamm"] = Value::Null;
        assert!(
            serde_json::from_value::<RecoveryRecipe>(unknown)
                .unwrap_err()
                .to_string()
                .contains("unknown field")
        );
    }
}
