//! GUI の Config file エディタが補完に使うカタログを、設定の JSON Schema から生成します。
//!
//! カタログは「テーブル名・キー名・有限な値候補」だけを持つ。説明文・既定値・利用者の設定は
//! 含めない。GUI は `config` crate に依存しないので、生成物 (`crates/gui/assets/
//! config-editor-catalog.json`) を同梱して読み込む。再生成:
//! `cargo run -p config --example dump_editor_catalog -- crates/gui/assets/config-editor-catalog.json`
//!
//! 形式 (`nodes` の添字が参照先):
//!
//! ```json
//! {"root":0,"nodes":[{"keys":{"log_level":1},"any":2,"item":3,"strings":["off"],"bool":true}]}
//! ```
//!
//! - `keys`: 名前が決まっている子。
//! - `any`: 任意の名前を取る子 (`providers.<name>` など)。名前の候補にはしない。
//! - `item`: 配列の要素。
//! - `strings` / `bool`: 値の有限な候補 (文字列の `enum` / `const`、真偽値)。

use std::collections::BTreeMap;

use serde_json::{Map, Value, json};

/// カタログから外すキーの経路。`core.restart.targets` は GUI からの編集を host が拒否するため、
/// 補完でも勧めない。`github` はまだ有効化していないため勧めない。
const EXCLUDED: &[&[&str]] = &[&["core", "restart", "targets"], &["github"]];

/// 再帰する型や極端に深い schema で止まるための上限。
const MAX_DEPTH: usize = 24;

/// 値の形。`oneOf` / `anyOf` の各枝はここへ併合する。
#[derive(Default)]
struct Shape {
    keys: BTreeMap<String, Shape>,
    any: Option<Box<Shape>>,
    item: Option<Box<Shape>>,
    strings: Vec<String>,
    boolean: bool,
}

impl Shape {
    fn merge(&mut self, other: Self) {
        for (name, shape) in other.keys {
            match self.keys.get_mut(&name) {
                Some(existing) => existing.merge(shape),
                None => {
                    self.keys.insert(name, shape);
                }
            }
        }
        merge_child(&mut self.any, other.any);
        merge_child(&mut self.item, other.item);
        for value in other.strings {
            if !self.strings.contains(&value) {
                self.strings.push(value);
            }
        }
        self.boolean |= other.boolean;
    }
}

fn merge_child(slot: &mut Option<Box<Shape>>, other: Option<Box<Shape>>) {
    match (slot.as_mut(), other) {
        (Some(existing), Some(shape)) => existing.merge(*shape),
        (None, Some(shape)) => *slot = Some(shape),
        _ => {}
    }
}

struct Reader<'a> {
    defs: &'a Map<String, Value>,
}

impl Reader<'_> {
    fn shape(&self, schema: &Value, path: &mut Vec<String>, refs: &mut Vec<String>) -> Shape {
        let mut shape = Shape::default();
        let Some(object) = schema.as_object() else {
            return shape;
        };
        if path.len() > MAX_DEPTH {
            return shape;
        }
        if let Some(name) = object
            .get("$ref")
            .and_then(Value::as_str)
            .and_then(|reference| reference.strip_prefix("#/$defs/"))
        {
            // 再帰する型は 1 周で打ち切る。
            if refs.iter().any(|seen| seen == name) {
                return shape;
            }
            if let Some(target) = self.defs.get(name) {
                refs.push(name.to_owned());
                shape.merge(self.shape(target, path, refs));
                refs.pop();
            }
            return shape;
        }
        for combinator in ["allOf", "anyOf", "oneOf"] {
            for branch in object
                .get(combinator)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                shape.merge(self.shape(branch, path, refs));
            }
        }
        match object.get("type") {
            Some(Value::String(kind)) => self.typed(&mut shape, kind, object, path, refs),
            Some(Value::Array(kinds)) => {
                for kind in kinds.iter().filter_map(Value::as_str) {
                    self.typed(&mut shape, kind, object, path, refs);
                }
            }
            _ => {}
        }
        // `properties` だけを持つ schema (type 省略) も表を表す。
        if object.get("type").is_none() {
            self.typed(&mut shape, "object", object, path, refs);
        }
        for value in object
            .get("enum")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(text) = value.as_str()
                && !shape.strings.iter().any(|seen| seen == text)
            {
                shape.strings.push(text.to_owned());
            }
        }
        if let Some(text) = object.get("const").and_then(Value::as_str)
            && !shape.strings.iter().any(|seen| seen == text)
        {
            shape.strings.push(text.to_owned());
        }
        shape
    }

    fn typed(
        &self,
        shape: &mut Shape,
        kind: &str,
        object: &Map<String, Value>,
        path: &mut Vec<String>,
        refs: &mut Vec<String>,
    ) {
        match kind {
            "boolean" => shape.boolean = true,
            "object" => {
                for (name, child) in object
                    .get("properties")
                    .and_then(Value::as_object)
                    .into_iter()
                    .flatten()
                {
                    path.push(name.clone());
                    let excluded = EXCLUDED.iter().any(|excluded| {
                        excluded.len() == path.len()
                            && excluded.iter().zip(path.iter()).all(|(a, b)| a == b)
                    });
                    if !excluded {
                        let child = self.shape(child, path, refs);
                        match shape.keys.get_mut(name) {
                            Some(existing) => existing.merge(child),
                            None => {
                                shape.keys.insert(name.clone(), child);
                            }
                        }
                    }
                    path.pop();
                }
                if let Some(extra) = object.get("additionalProperties").filter(|v| v.is_object()) {
                    path.push("*".to_owned());
                    let child = self.shape(extra, path, refs);
                    path.pop();
                    merge_child(&mut shape.any, Some(Box::new(child)));
                }
            }
            "array" => {
                if let Some(items) = object.get("items") {
                    path.push("[]".to_owned());
                    let child = self.shape(items, path, refs);
                    path.pop();
                    merge_child(&mut shape.item, Some(Box::new(child)));
                }
            }
            _ => {}
        }
    }
}

/// 形が同じ節点を 1 つにまとめて `nodes` へ並べる。子は親より先に並ぶので決定的な順序になる。
#[derive(Default)]
struct Interner {
    nodes: Vec<Value>,
    seen: BTreeMap<String, usize>,
}

impl Interner {
    fn intern(&mut self, shape: &Shape) -> usize {
        let mut node = Map::new();
        if !shape.keys.is_empty() {
            let keys: Map<String, Value> = shape
                .keys
                .iter()
                .map(|(name, child)| (name.clone(), json!(self.intern(child))))
                .collect();
            node.insert("keys".to_owned(), Value::Object(keys));
        }
        if let Some(any) = &shape.any {
            node.insert("any".to_owned(), json!(self.intern(any)));
        }
        if let Some(item) = &shape.item {
            node.insert("item".to_owned(), json!(self.intern(item)));
        }
        if !shape.strings.is_empty() {
            node.insert("strings".to_owned(), json!(shape.strings));
        }
        if shape.boolean {
            node.insert("bool".to_owned(), json!(true));
        }
        let node = Value::Object(node);
        let key = node.to_string();
        if let Some(index) = self.seen.get(&key) {
            return *index;
        }
        let index = self.nodes.len();
        self.nodes.push(node);
        self.seen.insert(key, index);
        index
    }
}

/// 現行の [`Config`](crate::types::Config) の schema から補完カタログを生成する。
///
/// 節点を 1 行に 1 つ置くので、schema の変更が差分として読める。
///
/// # Panics
///
/// `schemars` が生成した schema は常に JSON なので、読み直しの失敗は到達不能として扱う。
pub fn editor_catalog_json() -> String {
    let schema: Value = serde_json::from_str(&crate::json_schema())
        .expect("schemars が生成した Config schema は JSON として読める");
    let empty = Map::new();
    let defs = schema
        .get("$defs")
        .and_then(Value::as_object)
        .unwrap_or(&empty);
    let reader = Reader { defs };
    let root = reader.shape(&schema, &mut Vec::new(), &mut Vec::new());
    let mut interner = Interner::default();
    let root = interner.intern(&root);
    let mut out = format!("{{\"root\":{root},\"nodes\":[\n");
    for (index, node) in interner.nodes.iter().enumerate() {
        out.push_str("  ");
        out.push_str(&node.to_string());
        out.push_str(if index + 1 == interner.nodes.len() {
            "\n"
        } else {
            ",\n"
        });
    }
    out.push_str("]}\n");
    out
}
