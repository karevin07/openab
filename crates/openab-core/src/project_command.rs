//! Safe execution of administrator-configured repository commands.

use crate::config::{
    DiscordProjectCommandConfig, DiscordProjectCommandInputConfig,
    DiscordProjectCommandInputKind, PROJECT_COMMAND_BOOK_PLACEHOLDER,
    PROJECT_COMMAND_BOOK_SLUG_MAX_LEN,
};
use anyhow::{bail, Context, Result};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};
use tokio::io::{AsyncRead, AsyncReadExt};

const CAPTURE_LIMIT_BYTES: usize = 32 * 1024;
/// Discord String Select hard limit.
pub const BOOK_SELECT_MAX_OPTIONS: usize = 25;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorkspaceBook {
    pub slug: String,
    pub title: String,
}

#[derive(Debug)]
pub struct ProjectCommandOutput {
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub elapsed: Duration,
}

async fn read_capped<R>(mut reader: R) -> (Vec<u8>, bool)
where
    R: AsyncRead + Unpin,
{
    let mut captured = Vec::new();
    let mut chunk = [0u8; 4096];
    let mut truncated = false;
    loop {
        match reader.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let remaining = CAPTURE_LIMIT_BYTES.saturating_sub(captured.len());
                let keep = remaining.min(read);
                captured.extend_from_slice(&chunk[..keep]);
                truncated |= keep < read;
            }
        }
    }
    (captured, truncated)
}

#[cfg(unix)]
fn kill_process_group(pid: Option<u32>) {
    if let Some(pid) = pid.filter(|pid| *pid <= i32::MAX as u32) {
        // SAFETY: the child is spawned as its own process-group leader below.
        unsafe {
            libc::kill(-(pid as i32), libc::SIGKILL);
        }
    }
}

/// Whether `slug` is a safe book directory name (no path traversal).
pub fn is_valid_book_slug(slug: &str) -> bool {
    !slug.is_empty()
        && slug.len() <= PROJECT_COMMAND_BOOK_SLUG_MAX_LEN
        && slug
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-')
}

fn workspace_book_title(book_dir: &Path) -> String {
    let Ok(index) = fs::read_to_string(book_dir.join("00-index.md")) else {
        return String::new();
    };
    index
        .lines()
        .find_map(|line| {
            let title = line.trim().strip_prefix("# ")?.trim();
            (!title.is_empty()).then(|| title.to_string())
        })
        .unwrap_or_default()
}

/// List valid book directories under `workspace/books/`, sorted by slug.
///
/// Discord paginates this complete inventory into 25-option select menus.
pub fn list_workspace_books(workspace: &Path) -> Result<Vec<WorkspaceBook>> {
    let books_root = workspace.join("books");
    if !books_root.is_dir() {
        bail!("workspace has no books/ directory");
    }
    let mut slugs = Vec::new();
    for entry in fs::read_dir(&books_root).context("could not read books/ directory")? {
        let entry = entry.context("could not read books/ entry")?;
        let file_type = entry.file_type().context("could not stat books/ entry")?;
        if !file_type.is_dir() {
            continue;
        }
        let name = entry.file_name();
        let Some(slug) = name.to_str() else {
            continue;
        };
        if !is_valid_book_slug(slug) {
            continue;
        }
        slugs.push(WorkspaceBook {
            slug: slug.to_string(),
            title: workspace_book_title(&entry.path()),
        });
    }
    slugs.sort_by(|left, right| left.slug.cmp(&right.slug));
    Ok(slugs)
}

/// Confirm `slug` names an existing directory under `workspace/books/`.
pub fn validate_workspace_book(workspace: &Path, slug: &str) -> Result<PathBuf> {
    if !is_valid_book_slug(slug) {
        bail!("invalid book slug");
    }
    let book_dir = workspace.join("books").join(slug);
    let canonical_books = workspace
        .join("books")
        .canonicalize()
        .context("books/ directory is unavailable")?;
    let canonical_book = book_dir
        .canonicalize()
        .context("selected book directory is unavailable")?;
    if !canonical_book.starts_with(&canonical_books) || !canonical_book.is_dir() {
        bail!("selected book is outside books/");
    }
    Ok(canonical_book)
}

/// Validate and normalize one Discord modal parameter according to its configured kind.
pub fn validate_project_command_input(
    spec: &DiscordProjectCommandInputConfig,
    raw: &str,
) -> Result<String> {
    let trimmed = raw.trim();
    if trimmed.chars().any(char::is_control) {
        bail!("參數「{}」不可包含換行或控制字元", spec.label);
    }
    if trimmed.is_empty() {
        if spec.required {
            bail!("參數「{}」為必填欄位", spec.label);
        }
        return Ok(String::new());
    }
    let max_len = spec.max_len.unwrap_or(100).min(200);
    if trimmed.chars().count() > max_len {
        bail!("參數「{}」長度不可超過 {} 字元", spec.label, max_len);
    }
    match spec.kind {
        DiscordProjectCommandInputKind::NumericRange => {
            if let Some((start_str, end_str)) = trimmed.split_once('-') {
                if start_str.is_empty()
                    || end_str.is_empty()
                    || !start_str.bytes().all(|b| b.is_ascii_digit())
                    || !end_str.bytes().all(|b| b.is_ascii_digit())
                {
                    bail!(
                        "參數「{}」格式錯誤，請輸入正整數 N 或範圍 N-M（例如 119-123）",
                        spec.label
                    );
                }
                let start: u32 = start_str.parse().map_err(|_| {
                    anyhow::anyhow!("參數「{}」數字超出範圍（1..=99999）", spec.label)
                })?;
                let end: u32 = end_str.parse().map_err(|_| {
                    anyhow::anyhow!("參數「{}」數字超出範圍（1..=99999）", spec.label)
                })?;
                if !(1..=99_999).contains(&start) || !(1..=99_999).contains(&end) || start > end {
                    bail!(
                        "參數「{}」範圍無效，需為 1..=99999 且起始值不可大於結束值",
                        spec.label
                    );
                }
                Ok(format!("{start}-{end}"))
            } else {
                if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                    bail!(
                        "參數「{}」格式錯誤，請輸入正整數 N 或範圍 N-M（例如 119-123）",
                        spec.label
                    );
                }
                let value: u32 = trimmed.parse().map_err(|_| {
                    anyhow::anyhow!("參數「{}」數字超出範圍（1..=99999）", spec.label)
                })?;
                if !(1..=99_999).contains(&value) {
                    bail!("參數「{}」數值需介於 1 到 99999", spec.label);
                }
                Ok(value.to_string())
            }
        }
        DiscordProjectCommandInputKind::PositiveInt => {
            if !trimmed.bytes().all(|b| b.is_ascii_digit()) {
                bail!("參數「{}」必須為正整數（1..=99999）", spec.label);
            }
            let value: u32 = trimmed.parse().map_err(|_| {
                anyhow::anyhow!("參數「{}」數字超出範圍（1..=99999）", spec.label)
            })?;
            if !(1..=99_999).contains(&value) {
                bail!("參數「{}」數值需介於 1 到 99999", spec.label);
            }
            Ok(value.to_string())
        }
        DiscordProjectCommandInputKind::BooleanFlag => {
            match trimmed.to_ascii_lowercase().as_str() {
                "1" | "true" | "yes" | "on" => Ok("1".to_string()),
                "0" | "false" | "no" | "off" => Ok(String::new()),
                _ => bail!(
                    "參數「{}」布林值無效，請輸入 1/true/yes/on 或 0/false/no/off（或留空）",
                    spec.label
                ),
            }
        }
        DiscordProjectCommandInputKind::SafeText => Ok(trimmed.to_string()),
    }
}

/// Replace `{{book}}` (when `book_select` is enabled) and validated modal
/// `{{<input.id>}}` placeholders in a single pass without re-scanning values.
pub fn resolve_project_command_args_with_inputs(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
) -> Result<Vec<String>> {
    let selected_book = if command.book_select {
        let slug = book_slug.context("book_select command requires a selected book")?;
        if !is_valid_book_slug(slug) {
            bail!("invalid book slug");
        }
        Some(slug)
    } else {
        if book_slug.is_some() {
            bail!("command does not accept a book selection");
        }
        None
    };

    for key in inputs.keys() {
        if !command.inputs.iter().any(|spec| spec.id == *key) {
            bail!("unknown parameter `{key}` for command `{}`", command.id);
        }
    }

    let mut validated_inputs = BTreeMap::new();
    for spec in &command.inputs {
        let raw = inputs.get(&spec.id).map(String::as_str).unwrap_or("");
        let normalized = validate_project_command_input(spec, raw)?;
        validated_inputs.insert(spec.id.as_str(), normalized);
    }

    let mut replaced_book = false;
    let mut resolved = Vec::with_capacity(command.args.len());
    for arg in &command.args {
        let mut out = String::with_capacity(arg.len());
        let mut rest = arg.as_str();
        while let Some(open_idx) = rest.find("{{") {
            out.push_str(&rest[..open_idx]);
            let after_open = &rest[open_idx + 2..];
            let Some(close_idx) = after_open.find("}}") else {
                bail!("command args contain an unclosed placeholder");
            };
            let name = &after_open[..close_idx];
            if name == "book" {
                let Some(slug) = selected_book else {
                    bail!("command args still contain an unresolved book placeholder");
                };
                out.push_str(slug);
                replaced_book = true;
            } else if let Some(value) = validated_inputs.get(name) {
                out.push_str(value);
            } else {
                bail!("command args contain unresolved placeholder `{{{{{name}}}}}`");
            }
            rest = &after_open[close_idx + 2..];
        }
        out.push_str(rest);
        resolved.push(out);
    }

    if command.book_select && !replaced_book {
        bail!(
            "book_select command is missing the {PROJECT_COMMAND_BOOK_PLACEHOLDER} placeholder"
        );
    }

    Ok(resolved)
}

/// Replace the single `{{book}}` placeholder when `book_select` is enabled.
pub fn resolve_project_command_args(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
) -> Result<Vec<String>> {
    resolve_project_command_args_with_inputs(command, book_slug, &BTreeMap::new())
}

/// Display string for confirmation cards after optional book and input substitution.
pub fn project_command_argv_display_with_inputs(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
) -> Result<String> {
    let args = resolve_project_command_args_with_inputs(command, book_slug, inputs)?;
    Ok(std::iter::once(command.program.as_str())
        .chain(args.iter().map(String::as_str))
        .map(|value| {
            if value.is_empty() || value.chars().any(char::is_whitespace) {
                format!("{value:?}")
            } else {
                value.to_string()
            }
        })
        .collect::<Vec<_>>()
        .join(" "))
}

/// Display string for confirmation cards after optional book substitution.
pub fn project_command_argv_display(
    command: &DiscordProjectCommandConfig,
    book_slug: Option<&str>,
) -> Result<String> {
    project_command_argv_display_with_inputs(command, book_slug, &BTreeMap::new())
}

/// Execute one pre-validated command directly inside a repository workspace.
///
/// No shell is involved, arguments are literal, and the inherited environment
/// is cleared so Discord/OpenAB credentials cannot reach the child process.
pub async fn run_project_command(
    command: &DiscordProjectCommandConfig,
    workspace: &Path,
    book_slug: Option<&str>,
) -> Result<ProjectCommandOutput> {
    run_project_command_with_inputs(command, workspace, book_slug, &BTreeMap::new()).await
}

/// Execute one pre-validated command with validated modal inputs directly
/// inside a repository workspace.
pub async fn run_project_command_with_inputs(
    command: &DiscordProjectCommandConfig,
    workspace: &Path,
    book_slug: Option<&str>,
    inputs: &BTreeMap<String, String>,
) -> Result<ProjectCommandOutput> {
    let workspace = workspace
        .canonicalize()
        .context("repository workspace is unavailable")?;
    if !workspace.is_dir() || !workspace.join(".git").exists() {
        bail!("repository command workspace is not a Git repository");
    }

    if command.book_select {
        let slug = book_slug.context("book_select command requires a selected book")?;
        validate_workspace_book(&workspace, slug)?;
    }

    let args = resolve_project_command_args_with_inputs(command, book_slug, inputs)?;

    let mut process = tokio::process::Command::new(&command.program);
    process
        .args(&args)
        .current_dir(&workspace)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .env_clear()
        .env("LANG", "C.UTF-8")
        .env("LC_ALL", "C.UTF-8");
    if let Some(value) = std::env::var_os("HOME") {
        process.env("HOME", value);
    }
    if let Some(value) = std::env::var_os("PATH") {
        process.env("PATH", value);
    }
    #[cfg(unix)]
    if let Some(value) = std::env::var_os("USER") {
        process.env("USER", value);
    }
    #[cfg(windows)]
    for key in ["USERPROFILE", "USERNAME", "SystemRoot", "SystemDrive"] {
        if let Some(value) = std::env::var_os(key) {
            process.env(key, value);
        }
    }
    // Named by the operator in `env_passthrough`, copied from OpenAB's own
    // environment. A name the operator asked for but that is unset here is
    // skipped silently: the command reports its own missing-credential error,
    // which says more than a failure to start would.
    for key in &command.env_passthrough {
        if let Some(value) = std::env::var_os(key) {
            process.env(key, value);
        }
    }

    // Give every command its own process group so timeout termination also
    // reaches children spawned by make, npm, and similar task runners.
    #[cfg(unix)]
    unsafe {
        process.pre_exec(|| {
            if libc::setpgid(0, 0) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    let started = Instant::now();
    let mut child = process.spawn().with_context(|| {
        format!(
            "could not start configured executable `{}`",
            command.program
        )
    })?;
    #[cfg(unix)]
    let child_pid = child.id();
    let stdout = child
        .stdout
        .take()
        .context("configured command stdout is unavailable")?;
    let stderr = child
        .stderr
        .take()
        .context("configured command stderr is unavailable")?;
    let stdout_task = tokio::spawn(read_capped(stdout));
    let stderr_task = tokio::spawn(read_capped(stderr));

    let timeout = Duration::from_secs(command.timeout_seconds);
    let (status, timed_out) = match tokio::time::timeout(timeout, child.wait()).await {
        Ok(status) => (
            Some(status.context("could not wait for configured command")?),
            false,
        ),
        Err(_) => {
            #[cfg(unix)]
            kill_process_group(child_pid);
            #[cfg(not(unix))]
            let _ = child.kill().await;
            let _ = child.wait().await;
            (None, true)
        }
    };

    let (stdout, stdout_truncated) = stdout_task.await.unwrap_or_default();
    let (stderr, stderr_truncated) = stderr_task.await.unwrap_or_default();
    Ok(ProjectCommandOutput {
        exit_code: status.and_then(|status| status.code()),
        timed_out,
        stdout: String::from_utf8_lossy(&stdout).into_owned(),
        stderr: String::from_utf8_lossy(&stderr).into_owned(),
        truncated: stdout_truncated || stderr_truncated,
        elapsed: started.elapsed(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn command(program: &str, args: &[&str]) -> DiscordProjectCommandConfig {
        DiscordProjectCommandConfig {
            workspace_alias: "repo".into(),
            id: "test".into(),
            label: "Test".into(),
            description: String::new(),
            runner: crate::config::DiscordProjectCommandRunner::Local,
            program: program.into(),
            args: args.iter().map(|value| (*value).into()).collect(),
            timeout_seconds: 5,
            requires_confirmation: false,
            env_passthrough: Vec::new(),
            book_select: false,
            inputs: Vec::new(),
        }
    }

    fn repository_workspace() -> tempfile::TempDir {
        let workspace = tempfile::tempdir().unwrap();
        fs::create_dir(workspace.path().join(".git")).unwrap();
        workspace
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn executes_literal_arguments_in_repository() {
        let workspace = repository_workspace();
        let output = run_project_command(
            &command("printf", &["literal;not-shell-expanded"]),
            workspace.path(),
            None,
        )
        .await
        .unwrap();

        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.stdout, "literal;not-shell-expanded");
        assert!(output.stderr.is_empty());
        assert!(!output.timed_out);
    }

    /// The bridge scripts need the bot token, and the whole point of handing it
    /// over here is that the `.env` beside them can stop being mounted — the
    /// agent runs as the same uid and would otherwise just read the file.
    #[tokio::test]
    async fn passes_through_only_the_named_variables() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::env::set_var("OPENAB_TEST_WANTED", "wanted-value");
        std::env::set_var("OPENAB_TEST_UNWANTED", "secret");

        let mut config = command("printenv", &[]);
        config.env_passthrough = vec!["OPENAB_TEST_WANTED".into()];
        let output = run_project_command(&config, dir.path(), None)
            .await
            .unwrap();

        std::env::remove_var("OPENAB_TEST_WANTED");
        std::env::remove_var("OPENAB_TEST_UNWANTED");
        assert!(output.stdout.contains("OPENAB_TEST_WANTED=wanted-value"));
        // Everything else stays cleared: passthrough is an allowlist, not a door.
        assert!(!output.stdout.contains("OPENAB_TEST_UNWANTED"));
    }

    /// An operator can name a variable that is not set here — a deployment
    /// without the admin bot, say. Starting anyway lets the command report its
    /// own missing-credential message instead of failing to spawn.
    #[tokio::test]
    async fn a_missing_named_variable_does_not_stop_the_command() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        let mut config = command("printenv", &[]);
        config.env_passthrough = vec!["OPENAB_TEST_DEFINITELY_UNSET".into()];
        let output = run_project_command(&config, dir.path(), None)
            .await
            .unwrap();
        assert!(!output.stdout.contains("OPENAB_TEST_DEFINITELY_UNSET"));
    }

    #[tokio::test]
    async fn rejects_non_repository_workspace() {
        let workspace = tempfile::tempdir().unwrap();
        let error = run_project_command(&command("git", &["status"]), workspace.path(), None)
            .await
            .unwrap_err();

        assert!(error.to_string().contains("not a Git repository"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn terminates_command_after_timeout() {
        let workspace = repository_workspace();
        let mut configured = command("sleep", &["5"]);
        configured.timeout_seconds = 1;

        let output = run_project_command(&configured, workspace.path(), None)
            .await
            .unwrap();

        assert!(output.timed_out);
        assert_eq!(output.exit_code, None);
        assert!(output.elapsed < Duration::from_secs(3));
    }

    #[test]
    fn resolves_book_placeholder_only_when_book_select_is_enabled() {
        let mut configured = command("python3", &["sync.py", "--book", "{{book}}", "--force"]);
        configured.book_select = true;
        configured.requires_confirmation = true;
        let args = resolve_project_command_args(&configured, Some("heshi-mentu")).unwrap();
        assert_eq!(args, ["sync.py", "--book", "heshi-mentu", "--force"]);

        let err = resolve_project_command_args(&configured, None).unwrap_err();
        assert!(err.to_string().contains("requires a selected book"));

        let plain = command("python3", &["sync.py", "--yes"]);
        let err = resolve_project_command_args(&plain, Some("heshi-mentu")).unwrap_err();
        assert!(err.to_string().contains("does not accept a book selection"));
    }

    #[test]
    fn resolves_a_placeholder_embedded_in_a_make_variable() {
        let mut configured = command("make", &["epub", "BOOK={{book}}", "UPLOAD=gdrive"]);
        configured.book_select = true;
        configured.requires_confirmation = true;
        let args = resolve_project_command_args(&configured, Some("heshi-mentu")).unwrap();
        assert_eq!(args, ["epub", "BOOK=heshi-mentu", "UPLOAD=gdrive"]);
    }

    #[test]
    fn lists_and_validates_book_directories() {
        let workspace = repository_workspace();
        let books = workspace.path().join("books");
        fs::create_dir_all(books.join("heshi-mentu")).unwrap();
        fs::create_dir_all(books.join("blood-chalice")).unwrap();
        fs::write(books.join("readme.txt"), "no").unwrap();
        fs::create_dir_all(books.join("bad_name")).unwrap();

        fs::write(books.join("blood-chalice/00-index.md"), "# 血盞花\n").unwrap();

        let books = list_workspace_books(workspace.path()).unwrap();
        assert_eq!(
            books,
            [
                WorkspaceBook {
                    slug: "blood-chalice".into(),
                    title: "血盞花".into(),
                },
                WorkspaceBook {
                    slug: "heshi-mentu".into(),
                    title: String::new(),
                },
            ]
        );
        assert!(validate_workspace_book(workspace.path(), "heshi-mentu").is_ok());
        assert!(validate_workspace_book(workspace.path(), "../etc").is_err());
        assert!(validate_workspace_book(workspace.path(), "missing-book").is_err());
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn substitutes_selected_book_into_argv() {
        let workspace = repository_workspace();
        fs::create_dir_all(workspace.path().join("books/heshi-mentu")).unwrap();
        let mut configured = command("printf", &["%s", "{{book}}"]);
        configured.book_select = true;
        configured.requires_confirmation = true;

        let output = run_project_command(&configured, workspace.path(), Some("heshi-mentu"))
            .await
            .unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.stdout, "heshi-mentu");
    }

    fn input_spec(
        id: &str,
        kind: DiscordProjectCommandInputKind,
        required: bool,
    ) -> DiscordProjectCommandInputConfig {
        DiscordProjectCommandInputConfig {
            id: id.into(),
            label: id.into(),
            kind,
            required,
            placeholder: None,
            default: None,
            max_len: None,
        }
    }

    #[test]
    fn validates_all_project_command_input_kinds() {
        let range = input_spec("chapters", DiscordProjectCommandInputKind::NumericRange, false);
        assert_eq!(validate_project_command_input(&range, " 119-123 ").unwrap(), "119-123");
        assert_eq!(validate_project_command_input(&range, "42").unwrap(), "42");
        assert_eq!(validate_project_command_input(&range, "  ").unwrap(), "");
        assert!(validate_project_command_input(&range, "123-119").is_err());
        assert!(validate_project_command_input(&range, "0-10").is_err());
        assert!(validate_project_command_input(&range, "119;rm -rf /").is_err());

        let pos = input_spec("volume", DiscordProjectCommandInputKind::PositiveInt, true);
        assert_eq!(validate_project_command_input(&pos, "14").unwrap(), "14");
        assert!(validate_project_command_input(&pos, "").is_err());
        assert!(validate_project_command_input(&pos, "0").is_err());
        assert!(validate_project_command_input(&pos, "14-15").is_err());

        let flag = input_spec("longform", DiscordProjectCommandInputKind::BooleanFlag, false);
        for truthy in ["1", "true", "TRUE", "Yes", "on"] {
            assert_eq!(validate_project_command_input(&flag, truthy).unwrap(), "1");
        }
        for falsy in ["0", "false", "FALSE", "no", "off", ""] {
            assert_eq!(validate_project_command_input(&flag, falsy).unwrap(), "");
        }
        assert!(validate_project_command_input(&flag, "maybe").is_err());

        let safe = input_spec("note", DiscordProjectCommandInputKind::SafeText, false);
        assert_eq!(
            validate_project_command_input(&safe, " 古都篇（上） ").unwrap(),
            "古都篇（上）"
        );
        assert!(validate_project_command_input(&safe, "line1
line2").is_err());
        assert!(validate_project_command_input(&safe, "bad text").is_err());
        let mut capped = safe.clone();
        capped.max_len = Some(5);
        assert!(validate_project_command_input(&capped, "123456").is_err());
    }

    #[test]
    fn resolves_args_with_inputs_in_single_pass_and_handles_empty_values() {
        let mut configured = command(
            "make",
            &[
                "audiobook",
                "BOOK={{book}}",
                "CHAPTERS={{chapters}}",
                "VOLUME={{volume}}",
                "LONGFORM={{longform}}",
            ],
        );
        configured.book_select = true;
        configured.requires_confirmation = true;
        configured.inputs = vec![
            input_spec("chapters", DiscordProjectCommandInputKind::NumericRange, false),
            input_spec("volume", DiscordProjectCommandInputKind::PositiveInt, false),
            input_spec("longform", DiscordProjectCommandInputKind::BooleanFlag, false),
        ];

        let mut inputs = BTreeMap::new();
        inputs.insert("chapters".into(), "119-123".into());
        inputs.insert("longform".into(), "true".into());
        let resolved =
            resolve_project_command_args_with_inputs(&configured, Some("mahouka-highschool"), &inputs)
                .unwrap();
        assert_eq!(
            resolved,
            [
                "audiobook",
                "BOOK=mahouka-highschool",
                "CHAPTERS=119-123",
                "VOLUME=",
                "LONGFORM=1",
            ]
        );

        let mut note_cmd = command("python3", &["sync.py", "--book", "{{book}}", "--note", "{{note}}"]);
        note_cmd.book_select = true;
        note_cmd.requires_confirmation = true;
        note_cmd.inputs = vec![input_spec("note", DiscordProjectCommandInputKind::SafeText, false)];
        let mut tricky = BTreeMap::new();
        tricky.insert("note".into(), "{{book}} && rm -rf /".into());
        let resolved_note =
            resolve_project_command_args_with_inputs(&note_cmd, Some("mahouka-highschool"), &tricky)
                .unwrap();
        assert_eq!(
            resolved_note,
            ["sync.py", "--book", "mahouka-highschool", "--note", "{{book}} && rm -rf /"]
        );
        let empty_note =
            resolve_project_command_args_with_inputs(&note_cmd, Some("mahouka-highschool"), &BTreeMap::new())
                .unwrap();
        assert_eq!(empty_note, ["sync.py", "--book", "mahouka-highschool", "--note", ""]);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn runs_command_with_validated_inputs_without_shell() {
        let workspace = repository_workspace();
        fs::create_dir_all(workspace.path().join("books/mahouka-highschool")).unwrap();
        let mut configured = command("printf", &["%s|%s", "{{book}}", "{{note}}"]);
        configured.book_select = true;
        configured.requires_confirmation = true;
        configured.inputs = vec![input_spec("note", DiscordProjectCommandInputKind::SafeText, false)];

        let mut inputs = BTreeMap::new();
        inputs.insert("note".into(), "古都篇; $(whoami)".into());
        let output = run_project_command_with_inputs(
            &configured,
            workspace.path(),
            Some("mahouka-highschool"),
            &inputs,
        )
        .await
        .unwrap();
        assert_eq!(output.exit_code, Some(0));
        assert_eq!(output.stdout, "mahouka-highschool|古都篇; $(whoami)");
    }
}
