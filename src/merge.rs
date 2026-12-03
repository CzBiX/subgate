use serde_yaml_ng::{Mapping, Value};

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[error("`{0}` is not a sequence")]
pub struct MergeError(pub String);

#[derive(Default)]
struct Inserts {
    key: String,
    prepend: Option<Value>,
    append: Option<Value>,
}

/// Merges profile `profile` into base `base` (design §4.4).
pub fn merge(mut base: Mapping, profile: Mapping) -> Result<Mapping, MergeError> {
    let mut inserts: Vec<Inserts> = Vec::new();
    for (key, value) in profile {
        let special = key.as_str().and_then(|k| {
            let (is_prepend, target) = match (k.strip_prefix("prepend-"), k.strip_prefix("append-"))
            {
                (Some(t), _) => (true, t),
                (_, Some(t)) => (false, t),
                _ => return None,
            };
            (!target.is_empty()).then(|| (is_prepend, target.to_owned()))
        });
        let Some((is_prepend, target)) = special else {
            deep_merge(&mut base, key, value);
            continue;
        };
        let idx = match inserts.iter().position(|i| i.key == target) {
            Some(idx) => idx,
            None => {
                inserts.push(Inserts {
                    key: target,
                    ..Default::default()
                });
                inserts.len() - 1
            }
        };
        let slot = &mut inserts[idx];
        if is_prepend {
            slot.prepend = Some(value);
        } else {
            slot.append = Some(value);
        }
    }

    for Inserts {
        key,
        prepend,
        append,
    } in inserts
    {
        let middle = match base.get_mut(key.as_str()).map(std::mem::take) {
            None => Vec::new(),
            Some(Value::Sequence(seq)) => seq,
            Some(_) => return Err(MergeError(key)),
        };
        let mut out = into_seq(prepend, || format!("prepend-{key}"))?;
        out.extend(middle);
        out.extend(into_seq(append, || format!("append-{key}"))?);
        // Existing keys keep their position; new keys go last.
        base.insert(Value::String(key), Value::Sequence(out));
    }
    Ok(base)
}

fn into_seq(value: Option<Value>, name: impl FnOnce() -> String) -> Result<Vec<Value>, MergeError> {
    match value {
        None => Ok(Vec::new()),
        Some(Value::Sequence(seq)) => Ok(seq),
        Some(_) => Err(MergeError(name())),
    }
}

fn deep_merge(base: &mut Mapping, key: Value, value: Value) {
    match (base.get_mut(&key), value) {
        (Some(Value::Mapping(b)), Value::Mapping(p)) => {
            for (k, v) in p {
                deep_merge(b, k, v);
            }
        }
        (Some(slot), value) => *slot = value,
        (None, value) => {
            base.insert(key, value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn map(s: &str) -> Mapping {
        serde_yaml_ng::from_str(s).unwrap()
    }

    fn merged(b: &str, p: &str) -> Result<Mapping, MergeError> {
        merge(map(b), map(p))
    }

    #[test]
    fn maps_merge_recursively_keeping_order() {
        let out = merged(
            "a: 1\ndns:\n  enable: true\n  nameserver: [x]\n  fallback-filter:\n    geoip: true\nz: 2\n",
            "dns:\n  enhanced-mode: fake-ip\n  fallback-filter:\n    geoip-code: CN\nnew: 3\n",
        )
        .unwrap();
        assert_eq!(
            out,
            map(
                "a: 1\ndns:\n  enable: true\n  nameserver: [x]\n  fallback-filter:\n    geoip: true\n    geoip-code: CN\n  enhanced-mode: fake-ip\nz: 2\nnew: 3\n"
            )
        );
        let keys: Vec<_> = out.keys().map(|k| k.as_str().unwrap()).collect();
        assert_eq!(keys, ["a", "dns", "z", "new"]);
    }

    #[test]
    fn arrays_are_replaced() {
        assert_eq!(
            merged("rules: [a, b]\n", "rules: [c]\n").unwrap(),
            map("rules: [c]\n")
        );
    }

    #[test]
    fn type_conflicts_and_null_override() {
        assert_eq!(
            merged("dns: {enable: true}\n", "dns: [x]\n").unwrap(),
            map("dns: [x]\n")
        );
        assert_eq!(
            merged("dns: 1\n", "dns: {a: 1}\n").unwrap(),
            map("dns: {a: 1}\n")
        );
        assert_eq!(
            merged("dns: {enable: true}\n", "dns: null\n").unwrap(),
            map("dns: null\n")
        );
    }

    #[test]
    fn prepend_and_append() {
        let out = merged(
            "rules: [b]\nproxies: [p1]\n",
            "append-rules: [c]\nprepend-rules: [a]\nrules: [m]\nappend-proxy-groups: [g]\n",
        )
        .unwrap();
        assert_eq!(
            out,
            map("rules: [a, m, c]\nproxies: [p1]\nproxy-groups: [g]\n")
        );
    }

    #[test]
    fn special_keys_are_top_level_only() {
        let out = merged("dns: {}\n", "dns:\n  prepend-x: [a]\n").unwrap();
        assert_eq!(out, map("dns:\n  prepend-x: [a]\n"));
    }

    #[test]
    fn non_sequence_targets_fail() {
        assert_eq!(
            merged("rules: {a: 1}\n", "prepend-rules: [a]\n"),
            Err(MergeError("rules".into()))
        );
        assert_eq!(
            merged("rules: []\n", "append-rules: x\n"),
            Err(MergeError("append-rules".into()))
        );
        assert_eq!(
            merged("rules: []\n", "rules: 1\nprepend-rules: [a]\n"),
            Err(MergeError("rules".into()))
        );
    }
}
