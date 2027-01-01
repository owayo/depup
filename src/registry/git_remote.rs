//! `git ls-remote` を実行してリモートリポジトリの refs を取得する。
//!
//! レジストリアダプタのような HTTP ではなく、`git` コマンドを介して
//! ブランチ・タグ・HEAD のコミットハッシュを取得する。
//!
//! 認証は `GIT_ASKPASS` / SSH 鍵 / `.netrc` などの非対話的手段に任せる (passthrough)。
//! `GIT_TERMINAL_PROMPT=0` を付与するため、git の端末での対話プロンプトは発生せず、
//! 認証が必要な場合は即エラーになる。ssh はホスト鍵の確認やパスフレーズを端末から
//! 直接読むので、利用者が ssh の起動方法を決めていなければ `BATCH_SSH_COMMAND` を使う。

mod age;
pub(crate) use age::{GitAge, valid_trusted_git_url};
use std::collections::HashMap;
use std::ffi::OsStr;
use std::sync::{Arc, OnceLock};
use std::time::Duration;
use tokio::process::Command;
use tokio::sync::{Mutex, OnceCell};

/// 利用者が ssh の起動方法を決めていないときに `GIT_SSH_COMMAND` へ渡す ssh のコマンド
/// (Go の cmd/go と同じ)。`BatchMode=yes` は、ホスト鍵の確認やパスフレーズの入力を端末に
/// 求めずに失敗させる (`GIT_TERMINAL_PROMPT` が止めるのは git 自身の認証だけで、ssh は
/// 端末から直接読むので、タイムアウトまで止まっていた。#102)。`ControlMaster=no` は、
/// 接続を共有する ssh の常駐プロセスが出力のパイプを持ち続け、読み取りが終わらなくなる
/// のを防ぐ。
const BATCH_SSH_COMMAND: &str = "ssh -o ControlMaster=no -o BatchMode=yes";

/// `git config` の読み取りのタイムアウト
const GIT_CONFIG_TIMEOUT: Duration = Duration::from_secs(5);

/// `git ls-remote` 実行全体のタイムアウト
///
/// 認証待ちや応答しないリモートで無期限にブロックしないための安全弁。
/// タイムアウト時はエラーとして扱い、そのバージョンチェックはスキップされる。
const LS_REMOTE_TIMEOUT: Duration = Duration::from_secs(30);

/// git ls-remote の取得結果
#[derive(Debug, Clone, Default)]
pub struct GitRemoteRefs {
    /// `refs/heads/<name>` からコミットハッシュへの対応
    pub heads: HashMap<String, String>,
    /// `refs/tags/<name>` からコミットハッシュへの対応
    pub tags: HashMap<String, String>,
    /// `HEAD` に対応するコミットハッシュ
    pub head: Option<String>,
}

impl GitRemoteRefs {
    /// 指定されたブランチのコミットハッシュを取得する
    pub fn branch_commit(&self, name: &str) -> Option<&str> {
        self.heads.get(name).map(|s| s.as_str())
    }

    /// 指定されたタグのコミットハッシュを取得する。`^{}` (peeled) を優先する
    pub(crate) fn tag_commit(&self, name: &str) -> Option<&str> {
        let peeled = format!("{}^{{}}", name);
        self.tags
            .get(&peeled)
            .or_else(|| self.tags.get(name))
            .map(|s| s.as_str())
    }

    /// 利用可能な全タグ名を返す (`^{}` 接尾辞を除去済み)
    pub fn all_tag_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .tags
            .keys()
            .map(|k| k.trim_end_matches("^{}").to_string())
            .collect();
        names.sort();
        names.dedup();
        names
    }

    /// HEAD のコミットハッシュを取得する
    pub fn head_commit(&self) -> Option<&str> {
        self.head.as_deref()
    }
}

/// git ls-remote のエラー種別
#[derive(Debug, Clone, thiserror::Error)]
pub enum GitRemoteError {
    #[error("failed to spawn `git ls-remote {url}`: {message}")]
    SpawnFailed { url: String, message: String },
    #[error("`git ls-remote {url}` exited with status {status}: {stderr}")]
    CommandFailed {
        url: String,
        status: String,
        stderr: String,
    },
    #[error("invalid output from `git ls-remote {url}`: {message}")]
    InvalidOutput { url: String, message: String },
    #[error("`git ls-remote {url}` timed out after {seconds}s")]
    Timeout { url: String, seconds: u64 },
    #[error(
        "unsupported git URL scheme '{url}' (allowed: https://, http://, ssh://, git://, git@, file://)"
    )]
    UnsupportedUrlScheme { url: String },
}

/// 同じ URL から得た参照と、Cargo のタグ依存でだけ必要な安定版の順。
/// 公開 API が返す変更可能な `GitRemoteRefs` と分けて保持する。
pub(crate) struct GitRemoteSnapshot {
    url: String,
    pub(crate) refs: GitRemoteRefs,
    pub(crate) stable_tags: OnceLock<Vec<String>>,
}

impl GitRemoteSnapshot {
    pub(crate) fn new(url: &str, refs: GitRemoteRefs) -> Self {
        Self {
            url: url.to_owned(),
            refs,
            stable_tags: OnceLock::new(),
        }
    }
}

type CachedRemote = Arc<OnceCell<Result<Arc<GitRemoteSnapshot>, GitRemoteError>>>;

/// URL 単位でキャッシュする `git ls-remote` クライアント
#[derive(Clone, Default)]
pub struct GitRemote {
    cache: Arc<Mutex<HashMap<String, CachedRemote>>>,
    dates: age::Dates,
}

impl GitRemote {
    /// 新しい `GitRemote` を作る
    pub fn new() -> Self {
        Self::default()
    }

    /// `git ls-remote <url>` を実行して refs を取得する。
    /// 同一 URL に対する以降の呼び出しはキャッシュ結果を返す。
    pub async fn fetch(&self, url: &str) -> Result<GitRemoteRefs, GitRemoteError> {
        Ok(self.fetch_shared(url).await?.refs.clone())
    }

    pub(crate) async fn fetch_shared(
        &self,
        url: &str,
    ) -> Result<Arc<GitRemoteSnapshot>, GitRemoteError> {
        self.fetch_cached(url, || run_ls_remote(url)).await
    }

    #[cfg(test)]
    pub(crate) async fn seed_refs(&self, url: &str, output: &str) -> Arc<GitRemoteSnapshot> {
        self.fetch_cached(url, || async { Ok(parse_ls_remote_output(output)) })
            .await
            .unwrap()
    }

    /// 同じ URL の並行取得を 1 回に集約して結果をキャッシュする。
    async fn fetch_cached<F, Fut>(
        &self,
        url: &str,
        fetch: F,
    ) -> Result<Arc<GitRemoteSnapshot>, GitRemoteError>
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = Result<GitRemoteRefs, GitRemoteError>>,
    {
        let entry = {
            let mut cache = self.cache.lock().await;
            match cache.get(url) {
                Some(entry) => Arc::clone(entry),
                None => Arc::clone(cache.entry(url.to_owned()).or_default()),
            }
        };
        // 失敗も同じ実行内で共有する。別 URL の取得やタグの整列中はマップをロックしない。
        entry
            .get_or_init(|| async { Ok(Arc::new(GitRemoteSnapshot::new(url, fetch().await?))) })
            .await
            .clone()
    }
}

/// `git ls-remote` に渡してよい URL スキームかどうかを検証する
///
/// git の `ext::` トランスポート (例: `ext::sh -c <cmd>`) はリモートヘルパー経由で
/// 任意コマンドを実行できるため、マニフェスト由来の URL をそのまま渡すのは危険。
/// 既知の安全なトランスポートのみ許可リストで通す:
/// `https://` / `http://` / `ssh://` / `git://` / `file://` / `git@` (scp 形式)
fn is_allowed_git_url(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("ssh://")
        || lower.starts_with("git://")
        || lower.starts_with("file://")
        || lower.starts_with("git@")
}

/// URL の userinfo (`scheme://user:pass@host/...`) を伏せる。
///
/// git 依存の URL には CI 用のアクセストークンを埋め込む書き方
/// (`https://x-access-token:TOKEN@github.com/org/private.git`) があり、
/// fetch 失敗時のスキップ理由はテキスト出力・JSON 出力の両方でそのまま表示される。
/// 生の URL をエラーに保持するとトークンが CI ログや成果物へ残るため、
/// 表示経路に載る値だけ伏せる (キャッシュキーには生 URL を使い続ける)。
pub(crate) fn redact_url(url: &str) -> String {
    let Some(scheme_end) = url.find("://") else {
        // `git@host:path` 形式は userinfo にパスワードを持たない慣習なのでそのまま
        return url.to_string();
    };
    let authority_start = scheme_end + 3;
    let authority_end = url[authority_start..]
        .find('/')
        .map_or(url.len(), |idx| authority_start + idx);
    let authority = &url[authority_start..authority_end];
    match authority.rfind('@') {
        Some(at) => format!(
            "{}***@{}{}",
            &url[..authority_start],
            &authority[at + 1..],
            &url[authority_end..]
        ),
        None => url.to_string(),
    }
}

/// git のサブプロセス出力に混ざった URL / userinfo を伏せる。
fn redact_secrets(text: &str, url: &str) -> String {
    let mut redacted = text.replace(url, &redact_url(url));
    if let Some(scheme_end) = url.find("://") {
        let authority_start = scheme_end + 3;
        let authority_end = url[authority_start..]
            .find('/')
            .map_or(url.len(), |idx| authority_start + idx);
        if let Some(at) = url[authority_start..authority_end].rfind('@') {
            let userinfo = &url[authority_start..authority_start + at];
            // 秘密情報は `user:pass@` のパスワード部だけ。`ssh://git@github.com/...` の
            // ような `user@` 形式のユーザ名 (`git`) を全文置換すると、`github.com` が
            // `***hub.com` に、`repo.git` が `repo.***` に化けてメッセージ自体が壊れる。
            // AGENTS.md の「`git@host:path` 形式のユーザ名はトークンではないので保持する」
            // という方針とも整合させる。
            if let Some((_, password)) = userinfo.split_once(':')
                && !password.is_empty()
            {
                redacted = redacted.replace(password, "***");
            }
        }
    }
    redacted
}

/// `git ls-remote` のコマンド。`ssh_command` があれば `GIT_SSH_COMMAND` に渡す。
fn ls_remote_command(url: &str, ssh_command: Option<&str>) -> Command {
    let mut command = Command::new("git");
    command
        .arg("ls-remote")
        .arg("--")
        .arg(url)
        // 端末での認証プロンプトを禁止する。プロンプトが必要な場合は即エラーになり、
        // 認証情報の入力待ちで無期限にブロックしない (非対話的な認証手段は引き続き有効)。
        .env("GIT_TERMINAL_PROMPT", "0")
        // タイムアウトで future が drop された際に子プロセスを残さない
        .kill_on_drop(true);
    if let Some(ssh_command) = ssh_command {
        command.env("GIT_SSH_COMMAND", ssh_command);
    }
    command
}

/// `git ls-remote` に渡す `GIT_SSH_COMMAND`。利用者が ssh の起動方法を決めていれば
/// (環境変数の `GIT_SSH` / `GIT_SSH_COMMAND` か git の設定の `core.sshCommand`)、それを
/// 尊重して `None`。空の環境変数は Go の cmd/go と同じく決めていないものとして扱う。
pub(crate) fn batch_ssh_command(
    git_ssh: Option<&OsStr>,
    git_ssh_command: Option<&OsStr>,
    core_ssh_command: bool,
) -> Option<&'static str> {
    let set = |value: Option<&OsStr>| value.is_some_and(|value| !value.is_empty());
    (!set(git_ssh) && !set(git_ssh_command) && !core_ssh_command).then_some(BATCH_SSH_COMMAND)
}

/// この実行の環境で `git ls-remote` に渡す `GIT_SSH_COMMAND` (`batch_ssh_command`)。
/// git の設定は、環境変数で決まらないときに、実行の中で 1 回だけ読む。
async fn ls_remote_ssh_command() -> Option<&'static str> {
    static CORE_SSH_COMMAND: OnceCell<bool> = OnceCell::const_new();
    let git_ssh = std::env::var_os("GIT_SSH");
    let git_ssh_command = std::env::var_os("GIT_SSH_COMMAND");
    batch_ssh_command(git_ssh.as_deref(), git_ssh_command.as_deref(), false)?;
    let core_ssh_command = *CORE_SSH_COMMAND.get_or_init(has_core_ssh_command).await;
    batch_ssh_command(
        git_ssh.as_deref(),
        git_ssh_command.as_deref(),
        core_ssh_command,
    )
}

/// git の設定に `core.sshCommand` があるか。`git config --get` は設定がなければ終了コード 1
/// を返す。読めないときは無いものとして扱う (その場合は `git ls-remote` も失敗する)。
async fn has_core_ssh_command() -> bool {
    let output = Command::new("git")
        .args(["config", "--get", "core.sshCommand"])
        .kill_on_drop(true)
        .output();
    matches!(
        tokio::time::timeout(GIT_CONFIG_TIMEOUT, output).await,
        Ok(Ok(output)) if output.status.success() && !output.stdout.trim_ascii().is_empty()
    )
}

async fn run_ls_remote(url: &str) -> Result<GitRemoteRefs, GitRemoteError> {
    // 許可リスト外のスキーム (ext:: 等) は実行せず警告してスキップ
    // (呼び出し側がこのエラーを fetch failed として警告付きスキップ扱いにする)
    if !is_allowed_git_url(url) {
        eprintln!(
            "⚠ skipping git dependency with unsupported URL scheme: {} (allowed: https://, http://, ssh://, git://, git@, file://)",
            redact_url(url)
        );
        return Err(GitRemoteError::UnsupportedUrlScheme {
            url: redact_url(url),
        });
    }

    let output_future = ls_remote_command(url, ls_remote_ssh_command().await).output();

    let output = match tokio::time::timeout(LS_REMOTE_TIMEOUT, output_future).await {
        Ok(result) => result.map_err(|e| GitRemoteError::SpawnFailed {
            url: redact_url(url),
            message: e.to_string(),
        })?,
        Err(_) => {
            return Err(GitRemoteError::Timeout {
                url: redact_url(url),
                seconds: LS_REMOTE_TIMEOUT.as_secs(),
            });
        }
    };

    if !output.status.success() {
        // git は失敗時に URL をそのままエコーすることがあるため出力側も伏せる
        let stderr = redact_secrets(String::from_utf8_lossy(&output.stderr).trim(), url);
        return Err(GitRemoteError::CommandFailed {
            url: redact_url(url),
            status: output
                .status
                .code()
                .map(|c| c.to_string())
                .unwrap_or_else(|| "unknown".to_string()),
            stderr,
        });
    }

    let stdout =
        std::str::from_utf8(&output.stdout).map_err(|e| GitRemoteError::InvalidOutput {
            url: redact_url(url),
            message: e.to_string(),
        })?;

    Ok(parse_ls_remote_output(stdout))
}

/// `git ls-remote` 形式の文字列をパースする (テスト用に分離)
pub fn parse_ls_remote_output(text: &str) -> GitRemoteRefs {
    let mut refs = GitRemoteRefs::default();
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        // 形式: `<sha>\t<ref>`
        let mut parts = line.splitn(2, '\t');
        let Some(sha) = parts.next() else { continue };
        let Some(ref_name) = parts.next() else {
            continue;
        };
        if sha.len() < 7 || !sha.chars().all(|c| c.is_ascii_hexdigit()) {
            continue;
        }
        if ref_name == "HEAD" {
            refs.head = Some(sha.to_string());
        } else if let Some(branch) = ref_name.strip_prefix("refs/heads/") {
            refs.heads.insert(branch.to_string(), sha.to_string());
        } else if let Some(tag) = ref_name.strip_prefix("refs/tags/") {
            refs.tags.insert(tag.to_string(), sha.to_string());
        }
    }
    refs
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Issue #102: 利用者が ssh の起動方法を決めていなければ、ホスト鍵の確認やパスフレーズの
    /// 入力を求めない ssh を使う。決めていれば (環境変数か core.sshCommand) 尊重する。
    #[test]
    fn ssh_prompts_are_disabled_unless_the_user_configures_ssh() {
        let set = |value: &'static str| Some(OsStr::new(value));
        assert_eq!(
            batch_ssh_command(None, None, false),
            Some(BATCH_SSH_COMMAND)
        );
        assert_eq!(
            batch_ssh_command(set(""), set(""), false),
            Some(BATCH_SSH_COMMAND)
        );
        assert_eq!(batch_ssh_command(set("plink"), None, false), None);
        assert_eq!(batch_ssh_command(None, set("ssh -i key"), false), None);
        assert_eq!(batch_ssh_command(None, None, true), None);
    }

    #[test]
    fn ls_remote_disables_git_prompts_and_passes_the_batch_ssh_command() {
        let envs = |command: &Command| -> Vec<(String, Option<String>)> {
            command
                .as_std()
                .get_envs()
                .map(|(key, value)| {
                    (
                        key.to_string_lossy().into_owned(),
                        value.map(|value| value.to_string_lossy().into_owned()),
                    )
                })
                .collect()
        };
        let url = "ssh://git@git.example.com/org/foo.git";
        let batch = envs(&ls_remote_command(url, Some(BATCH_SSH_COMMAND)));
        assert!(batch.contains(&("GIT_TERMINAL_PROMPT".into(), Some("0".into()))));
        assert!(batch.contains(&("GIT_SSH_COMMAND".into(), Some(BATCH_SSH_COMMAND.into()))));
        // 利用者の ssh の設定を尊重するときは GIT_SSH_COMMAND を上書きしない
        let user = envs(&ls_remote_command(url, None));
        assert!(user.contains(&("GIT_TERMINAL_PROMPT".into(), Some("0".into()))));
        assert!(!user.iter().any(|(key, _)| key == "GIT_SSH_COMMAND"));
    }

    #[test]
    fn test_parse_basic() {
        let out = "\
0123456789abcdef0123456789abcdef01234567\tHEAD
0123456789abcdef0123456789abcdef01234567\trefs/heads/main
aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa\trefs/heads/dev
1111111111111111111111111111111111111111\trefs/tags/v1.0.0
2222222222222222222222222222222222222222\trefs/tags/v1.0.0^{}
";
        let refs = parse_ls_remote_output(out);
        assert_eq!(
            refs.head.as_deref(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            refs.branch_commit("main"),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            refs.branch_commit("dev"),
            Some("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        );
        // peeled が優先される
        assert_eq!(
            refs.tag_commit("v1.0.0"),
            Some("2222222222222222222222222222222222222222")
        );
    }

    #[test]
    fn test_parse_invalid_lines_skipped() {
        let out = "\
not-a-sha\trefs/heads/bogus
\t
0123456789abcdef0123456789abcdef01234567\trefs/heads/main
";
        let refs = parse_ls_remote_output(out);
        assert_eq!(refs.heads.len(), 1);
        assert!(refs.branch_commit("bogus").is_none());
        assert!(refs.branch_commit("main").is_some());
    }

    #[test]
    fn test_all_tag_names_dedupes_peeled() {
        let out = "\
1111111111111111111111111111111111111111\trefs/tags/v1.0.0
2222222222222222222222222222222222222222\trefs/tags/v1.0.0^{}
3333333333333333333333333333333333333333\trefs/tags/v1.1.0
";
        let refs = parse_ls_remote_output(out);
        let names = refs.all_tag_names();
        assert_eq!(names, vec!["v1.0.0".to_string(), "v1.1.0".to_string()]);
    }

    #[test]
    fn test_tag_commit_without_peeled() {
        let out = "\
1111111111111111111111111111111111111111\trefs/tags/v1.0.0
";
        let refs = parse_ls_remote_output(out);
        assert_eq!(
            refs.tag_commit("v1.0.0"),
            Some("1111111111111111111111111111111111111111")
        );
    }

    #[test]
    fn test_head_commit_accessor() {
        let out = "0123456789abcdef0123456789abcdef01234567\tHEAD\n";
        let refs = parse_ls_remote_output(out);
        assert_eq!(
            refs.head_commit(),
            Some("0123456789abcdef0123456789abcdef01234567")
        );
    }

    /// バグ回帰テスト: 既知の安全なトランスポートのみ許可する。
    /// 以前はマニフェスト由来の URL を無検証で `git ls-remote` に渡していたため、
    /// `ext::sh -c <cmd>` のようなリモートヘルパー構文で任意コマンド実行が可能だった。
    #[test]
    fn test_allowed_git_url_schemes() {
        assert!(is_allowed_git_url("https://github.com/owner/repo.git"));
        assert!(is_allowed_git_url("http://internal.example.com/repo.git"));
        assert!(is_allowed_git_url("ssh://git@github.com/owner/repo.git"));
        assert!(is_allowed_git_url("git://github.com/owner/repo.git"));
        assert!(is_allowed_git_url("file:///path/to/repo"));
        // scp 形式
        assert!(is_allowed_git_url("git@github.com:owner/repo.git"));
        // スキームは大文字小文字を区別しない
        assert!(is_allowed_git_url("HTTPS://github.com/owner/repo.git"));
    }

    #[test]
    fn test_disallowed_git_url_schemes() {
        // ext:: トランスポートは任意コマンド実行が可能なため拒否する
        assert!(!is_allowed_git_url("ext::sh -c whoami"));
        assert!(!is_allowed_git_url("ext::git --namespace=foo %s /repo"));
        // その他のリモートヘルパー / 不明スキームも拒否
        assert!(!is_allowed_git_url("transport::address"));
        assert!(!is_allowed_git_url("ftp://example.com/repo.git"));
        // スキームなしの相対/絶対パスも拒否 (file:// を明示させる)
        assert!(!is_allowed_git_url("/path/to/repo"));
        assert!(!is_allowed_git_url("../relative/repo"));
        assert!(!is_allowed_git_url(""));
    }

    /// 許可リスト外 URL は fetch がコマンド実行せずエラーを返す
    #[tokio::test]
    async fn test_fetch_rejects_unsupported_scheme() {
        let remote = GitRemote::new();
        let result = remote.fetch("ext::sh -c whoami").await;
        assert!(matches!(
            result,
            Err(GitRemoteError::UnsupportedUrlScheme { .. })
        ));
    }

    #[tokio::test]
    async fn test_fetch_cached_coalesces_concurrent_requests() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let remote = GitRemote::new();
        let calls = Arc::new(AtomicUsize::new(0));
        let first_calls = Arc::clone(&calls);
        let second_calls = Arc::clone(&calls);

        let first = remote.fetch_cached("https://example.com/repo.git", move || async move {
            first_calls.fetch_add(1, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_millis(20)).await;
            Ok(GitRemoteRefs::default())
        });
        let second = remote.fetch_cached("https://example.com/repo.git", move || async move {
            second_calls.fetch_add(1, Ordering::SeqCst);
            Ok(GitRemoteRefs::default())
        });

        let (first_result, second_result) = tokio::join!(first, second);
        assert!(Arc::ptr_eq(&first_result.unwrap(), &second_result.unwrap()));
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn shared_refs_keep_public_copies_independent_and_cache_failures() {
        let remote = GitRemote::new();
        let url = "https://example.com/repo.git";
        let snapshot = remote
            .seed_refs(url, "aaaaaaa\trefs/heads/main\nbbbbbbb\trefs/tags/v1.0.0\n")
            .await;
        let mut owned = remote.fetch(url).await.unwrap();
        owned.heads.clear();
        owned.tags.clear();
        let cached = remote.clone().fetch_shared(url).await.unwrap();
        assert!(Arc::ptr_eq(&snapshot, &cached));
        assert_eq!(cached.refs.branch_commit("main"), Some("aaaaaaa"));
        assert_eq!(cached.refs.tag_commit("v1.0.0"), Some("bbbbbbb"));
        assert!(cached.stable_tags.get().is_none());

        let failed = "https://example.com/missing.git";
        let _ = remote
            .fetch_cached(failed, || async {
                Err(GitRemoteError::Timeout {
                    url: failed.to_owned(),
                    seconds: 1,
                })
            })
            .await;
        assert!(matches!(
            remote
                .fetch_cached(failed, || async { panic!("failure must be cached") })
                .await,
            Err(GitRemoteError::Timeout { seconds: 1, .. })
        ));
    }

    #[tokio::test]
    async fn stable_tag_order_is_lazy_and_shared_by_url() {
        let remote = GitRemote::new();
        let url = "https://example.com/repo.git";
        let snapshot = remote
            .seed_refs(
                url,
                "aaaaaaa\trefs/tags/v1.0.0\n\
                 bbbbbbb\trefs/tags/v1.2.0\n\
                 ccccccc\trefs/tags/v1.2.0^{}\n\
                 ddddddd\trefs/tags/1.2.0\n\
                 eeeeeee\trefs/tags/20250101-hotfix\n\
                 fffffff\trefs/tags/v2.0.0-rc.1\n",
            )
            .await;
        assert!(snapshot.stable_tags.get().is_none());
        let tags = snapshot.stable_tags();
        assert_eq!(tags, ["1.2.0", "v1.2.0", "v1.0.0"]);
        let cached = remote.fetch_shared(url).await.unwrap();
        assert!(std::ptr::eq(tags, cached.stable_tags()));
    }

    #[tokio::test]
    async fn test_fetch_cached_keeps_different_urls_concurrent() {
        let remote = GitRemote::new();
        let barrier = Arc::new(tokio::sync::Barrier::new(2));
        let first_barrier = Arc::clone(&barrier);
        let second_barrier = Arc::clone(&barrier);

        let requests = async {
            let first = remote.fetch_cached("https://example.com/one.git", move || async move {
                first_barrier.wait().await;
                Ok(GitRemoteRefs::default())
            });
            let second = remote.fetch_cached("https://example.com/two.git", move || async move {
                second_barrier.wait().await;
                Ok(GitRemoteRefs::default())
            });
            tokio::join!(first, second)
        };

        let (first_result, second_result) = tokio::time::timeout(Duration::from_secs(2), requests)
            .await
            .expect("異なる URL の取得が並行実行される");
        assert!(first_result.is_ok());
        assert!(second_result.is_ok());
    }

    #[test]
    fn test_timeout_error_message() {
        let err = GitRemoteError::Timeout {
            url: "https://example.com/repo.git".to_string(),
            seconds: 30,
        };
        let msg = err.to_string();
        assert!(msg.contains("timed out"));
        assert!(msg.contains("30"));
    }

    #[test]
    fn test_ls_remote_timeout_constant() {
        // 実行全体の安全弁は 30 秒
        assert_eq!(LS_REMOTE_TIMEOUT, Duration::from_secs(30));
    }

    /// 回帰テスト: git 依存の URL に埋め込まれたアクセストークンは、fetch 失敗時の
    /// スキップ理由としてテキスト出力・JSON 出力にそのまま載っていた。
    #[test]
    fn test_redact_url_hides_userinfo() {
        assert_eq!(
            redact_url("https://x-access-token:ghp_SECRETVALUE@github.com/org/private.git"),
            "https://***@github.com/org/private.git"
        );
        assert_eq!(
            redact_url("https://user@gitlab.example.com/group/repo.git"),
            "https://***@gitlab.example.com/group/repo.git"
        );
        // userinfo が無い URL はそのまま
        assert_eq!(
            redact_url("https://github.com/org/public.git"),
            "https://github.com/org/public.git"
        );
        // `git@host:path` 形式のユーザ名はトークンではないので保持する
        assert_eq!(
            redact_url("git@github.com:org/repo.git"),
            "git@github.com:org/repo.git"
        );
    }

    /// git の stderr に URL や userinfo がエコーされてもトークンを残さない。
    #[test]
    fn test_redact_secrets_scrubs_stderr() {
        let url = "https://x-access-token:ghp_SECRETVALUE@github.com/org/private.git";
        let stderr = format!("fatal: unable to access '{}': 403", url);
        let redacted = redact_secrets(&stderr, url);
        assert!(!redacted.contains("ghp_SECRETVALUE"), "{}", redacted);
        assert!(
            redacted.contains("***@github.com/org/private.git"),
            "{}",
            redacted
        );

        // userinfo だけがエコーされる場合も伏せる
        let partial = "remote: rejected for x-access-token:ghp_SECRETVALUE";
        assert!(!redact_secrets(partial, url).contains("ghp_SECRETVALUE"));
    }

    /// エラー表示 (Display) にも生の URL が出ないこと。
    #[test]
    fn test_git_remote_error_display_is_redacted() {
        let url = "https://x-access-token:ghp_SECRETVALUE@github.com/org/private.git";
        let err = GitRemoteError::Timeout {
            url: redact_url(url),
            seconds: 30,
        };
        assert!(!err.to_string().contains("ghp_SECRETVALUE"), "{}", err);
    }
}
