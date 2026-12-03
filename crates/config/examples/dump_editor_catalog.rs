//! GUI の Config file エディタ用の補完カタログを標準出力、または指定パスのファイルへ出力する例です。
//!
//! 同梱物の再生成: `cargo run -p config --example dump_editor_catalog -- crates/gui/assets/config-editor-catalog.json`

use std::path::PathBuf;

fn main() {
    let catalog = config::editor_catalog_json();

    match std::env::args_os().nth(1).map(PathBuf::from) {
        Some(path) => std::fs::write(&path, &catalog)
            .unwrap_or_else(|e| panic!("カタログを書き出せない: {}: {e}", path.display())),
        None => print!("{catalog}"),
    }
}
