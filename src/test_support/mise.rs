//! 偽の mise の応答 (mise が入れ直したパッケージマネージャーを解決し直すテスト用、#237)
use crate::package_manager::{InstallResult, PreparedInstall};
use std::path::Path;

/// `mise ls --current --json` の、`source` の設定で `tool` の `version` を使う出力
pub(crate) fn current_tools(tool: &str, version: &str, source: &Path, installed: bool) -> String {
    serde_json::json!({
        tool: [{
            "version": version,
            "requested_version": version,
            "install_path": "/mise/installs",
            "source": { "type": "mise.toml", "path": source },
            "installed": installed,
            "active": true,
        }]
    })
    .to_string()
}

/// `command` が標準出力に `stdout` を書いて成功した結果
pub(crate) fn succeeded(command: &PreparedInstall, stdout: String) -> InstallResult {
    InstallResult::success(
        command.language,
        command.argv.join(" "),
        stdout,
        String::new(),
    )
}

/// `mise ls --current --json` には `source` の設定で `tool` の `version` を使うと、`mise which` には
/// `program` と答える。それ以外のコマンドには `None`
pub(crate) fn answer_reresolution(
    command: &PreparedInstall,
    (tool, version): (&str, &str),
    source: &Path,
    program: &Path,
) -> Option<InstallResult> {
    let stdout = match command.argv.iter().map(String::as_str).collect::<Vec<_>>()[..] {
        ["mise", "ls", "--current", "--json"] => current_tools(tool, version, source, true),
        ["mise", "which", "--", name] if name == tool => format!("{}\n", program.display()),
        _ => return None,
    };
    Some(succeeded(command, stdout))
}
