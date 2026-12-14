use crate::fs_safe::{extract_external_mountpoint, is_mountpoint_accessible};
use crate::targets::cold_cache::collect_cold_caches;
use crate::targets::discovery::{custom_target_mcp_configs, discover_dynamic_mcp_configs};
use crate::types::{
    CleanerContext, ColdCacheEntry, KillProcessResult, McpAuditReport, McpEntry, McpProcessInfo,
    McpTransport,
};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::thread;
use std::time::Duration;
use sysinfo::{Pid, ProcessRefreshKind, RefreshKind, System, UpdateKind};

pub(crate) struct RawMcpServer {
    pub location_path: Vec<String>,
    pub name: String,
    pub transport: McpTransport,
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub url: Option<String>,
}

fn path_exists_as_executable(p: &Path) -> bool {
    #[cfg(windows)]
    {
        if p.is_file() {
            return true;
        }
        if p.extension().is_none() {
            let raw = p.to_string_lossy();
            let pathext =
                std::env::var("PATHEXT").unwrap_or_else(|_| ".COM;.EXE;.BAT;.CMD;.PS1".to_string());
            for ext in pathext.split(';').map(str::trim).filter(|e| !e.is_empty()) {
                let with_ext = if ext.starts_with('.') {
                    format!("{raw}{ext}")
                } else {
                    format!("{raw}.{ext}")
                };
                if Path::new(&with_ext).is_file() {
                    return true;
                }
            }
            for ext in [".exe", ".cmd", ".bat", ".ps1", ".com"] {
                if Path::new(&format!("{raw}{ext}")).is_file() {
                    return true;
                }
            }
        }
        false
    }
    #[cfg(not(windows))]
    {
        p.is_file()
    }
}

fn candidate_exists_in_dir(dir: &Path, bin: &str) -> bool {
    path_exists_as_executable(&dir.join(bin))
}

fn expand_command_vars_with_home(raw: &str, home_dir: Option<&Path>) -> String {
    let mut out = raw.to_string();
    let lower = out.to_ascii_lowercase();
    let resolved_home = || home_dir.map(Path::to_path_buf).or_else(dirs::home_dir);
    for key in [
        "USERPROFILE",
        "APPDATA",
        "LOCALAPPDATA",
        "ProgramFiles",
        "ProgramFiles(x86)",
    ] {
        let token_lower = format!("%{}%", key.to_ascii_lowercase());
        if lower.contains(&token_lower) {
            let val = if key == "USERPROFILE" {
                home_dir
                    .map(|h| h.to_string_lossy().to_string())
                    .or_else(|| std::env::var(key).ok())
                    .or_else(|| dirs::home_dir().map(|h| h.to_string_lossy().to_string()))
            } else {
                std::env::var(key).ok()
            };
            if let Some(replacement) = val {
                let mut search_from = 0;
                while search_from < out.len() {
                    let tail_lower = out[search_from..].to_ascii_lowercase();
                    let Some(rel_idx) = tail_lower.find(&token_lower) else {
                        break;
                    };
                    let idx = search_from + rel_idx;
                    out.replace_range(idx..idx + token_lower.len(), &replacement);
                    search_from = idx + replacement.len();
                }
            }
        }
    }
    if matches!(out.as_str(), "~" | "$HOME" | "${HOME}") {
        if let Some(home) = resolved_home() {
            return home.to_string_lossy().to_string();
        }
    }
    if let Some(rest) = out
        .strip_prefix("~/")
        .or_else(|| out.strip_prefix("~\\"))
        .or_else(|| out.strip_prefix("$HOME/"))
        .or_else(|| out.strip_prefix("$HOME\\"))
        .or_else(|| out.strip_prefix("${HOME}/"))
        .or_else(|| out.strip_prefix("${HOME}\\"))
    {
        if let Some(home) = resolved_home() {
            return home.join(rest).to_string_lossy().to_string();
        }
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DeadMcpReason {
    CommandNotFound(String),
    MissingLocalTarget(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TargetKind {
    FileOrDir,
    Directory,
    ExecutableOrFile,
    NodeScript,
    TsOrJsScript,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LocalTargetCandidate {
    pub raw: String,
    pub resolved: PathBuf,
    pub kind: TargetKind,
}

fn tokenize_command_line(raw: &str) -> Vec<String> {
    let mut tokens = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;

    for ch in raw.chars() {
        match quote {
            Some(q) if ch == q => {
                quote = None;
            }
            Some(_) => {
                cur.push(ch);
            }
            None if ch == '"' || ch == '\'' => {
                quote = Some(ch);
            }
            None if ch.is_whitespace() => {
                if !cur.is_empty() {
                    tokens.push(std::mem::take(&mut cur));
                }
            }
            None => {
                cur.push(ch);
            }
        }
    }
    if !cur.is_empty() {
        tokens.push(cur);
    }
    tokens
}

fn contains_unresolved_template(raw: &str) -> bool {
    if raw.contains("${") {
        return true;
    }
    if let Some(first) = raw.find('%') {
        if let Some(rel_end) = raw[first + 1..].find('%') {
            if rel_end > 0 {
                return true;
            }
        }
    }
    let bytes = raw.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b'$' {
            if let Some(&next) = bytes.get(i + 1) {
                if next.is_ascii_alphabetic() || next == b'_' {
                    return true;
                }
            }
        }
    }
    false
}

fn is_windows_drive_path(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && (bytes[2] == b'\\' || bytes[2] == b'/')
}

fn is_windows_unc_path(s: &str) -> bool {
    let Some(rest) = s.strip_prefix(r"\\") else {
        return false;
    };
    let mut parts = rest.split('\\').filter(|p| !p.is_empty());
    parts.next().is_some() && parts.next().is_some()
}

fn is_unix_absolute_path(s: &str) -> bool {
    s.starts_with('/') && s.len() > 1 && !s.starts_with("//")
}

fn is_absolute_local_path(s: &str) -> bool {
    is_unix_absolute_path(s) || is_windows_drive_path(s) || is_windows_unc_path(s)
}

fn is_explicit_relative_path(s: &str) -> bool {
    s.starts_with("./") || s.starts_with("../") || s.starts_with(".\\") || s.starts_with("..\\")
}

fn is_script_filename(s: &str) -> bool {
    let lower = s.to_ascii_lowercase();
    lower.ends_with(".py")
        || lower.ends_with(".js")
        || lower.ends_with(".mjs")
        || lower.ends_with(".cjs")
        || lower.ends_with(".ts")
        || lower.ends_with(".mts")
        || lower.ends_with(".cts")
        || lower.ends_with(".sh")
        || lower.ends_with(".ps1")
}

fn normalize_runner_name(bin: &str) -> String {
    let base = path_basename_no_win_ext(bin);
    if base == "nodejs" {
        return "node".to_string();
    }
    if base == "py" || base == "pypy" || base == "pypy3" {
        return "python".to_string();
    }
    if let Some(rest) = base.strip_prefix("python") {
        if rest.is_empty() || rest.chars().all(|c| c.is_ascii_digit() || c == '.') {
            return "python".to_string();
        }
    }
    base
}

fn strip_python_extras(raw: &str) -> &str {
    if let Some(open) = raw.rfind('[') {
        if raw.ends_with(']') && open > 0 {
            let inside = &raw[open + 1..raw.len() - 1];
            if !inside.is_empty()
                && !inside.contains('/')
                && !inside.contains('\\')
                && inside.bytes().all(|b| {
                    b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b',' | b'.' | b' ')
                })
            {
                return &raw[..open];
            }
        }
    }
    raw
}

fn make_local_candidate(
    raw: &str,
    kind: TargetKind,
    home_dir: Option<&Path>,
) -> Option<LocalTargetCandidate> {
    let cleaned = raw.trim().trim_matches(['"', '\'']);
    if cleaned.is_empty() {
        return None;
    }
    let expanded = expand_command_vars_with_home(cleaned, home_dir);
    if contains_unresolved_template(&expanded) || !is_absolute_local_path(&expanded) {
        return None;
    }
    Some(LocalTargetCandidate {
        raw: cleaned.to_string(),
        resolved: PathBuf::from(expanded),
        kind,
    })
}

fn make_uv_local_spec_candidate(
    raw: &str,
    home_dir: Option<&Path>,
) -> Option<LocalTargetCandidate> {
    let cleaned = raw.trim().trim_matches(['"', '\'']);
    if cleaned.is_empty() {
        return None;
    }
    let expanded = expand_command_vars_with_home(cleaned, home_dir);
    if contains_unresolved_template(&expanded) || !is_absolute_local_path(&expanded) {
        return None;
    }
    let path = PathBuf::from(&expanded);
    if !path.exists() {
        let without_extras = strip_python_extras(&expanded);
        if without_extras != expanded {
            return Some(LocalTargetCandidate {
                raw: cleaned.to_string(),
                resolved: PathBuf::from(without_extras),
                kind: TargetKind::FileOrDir,
            });
        }
    }
    Some(LocalTargetCandidate {
        raw: cleaned.to_string(),
        resolved: path,
        kind: TargetKind::FileOrDir,
    })
}

fn split_flag_value<'a>(arg: &'a str, flags: &[&'a str]) -> Option<(&'a str, Option<&'a str>)> {
    for &flag in flags {
        if arg == flag {
            return Some((flag, None));
        }
        if let Some(rest) = arg.strip_prefix(flag) {
            if let Some(val) = rest.strip_prefix('=') {
                return Some((flag, Some(val)));
            }
        }
    }
    None
}

fn split_command_and_inline_args(
    command: &str,
    has_separate_args: bool,
    home_dir: Option<&Path>,
) -> Option<(String, Vec<String>)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }
    let unquoted_full = trimmed.trim_matches(['"', '\'']);
    let has_interior_quotes = unquoted_full.contains(['"', '\'']);
    let expanded_full = expand_command_vars_with_home(unquoted_full, home_dir);
    let raw_path = Path::new(&expanded_full);
    if !has_interior_quotes && raw_path.is_absolute() && path_exists_as_executable(raw_path) {
        return Some((expanded_full, Vec::new()));
    }
    if !has_interior_quotes && has_separate_args && is_absolute_local_path(&expanded_full) {
        return Some((expanded_full, Vec::new()));
    }
    let lower = expanded_full.to_ascii_lowercase();
    if !has_interior_quotes
        && is_absolute_local_path(&expanded_full)
        && (lower.ends_with(".exe")
            || lower.ends_with(".cmd")
            || lower.ends_with(".bat")
            || lower.ends_with(".ps1")
            || lower.ends_with(".com"))
    {
        return Some((expanded_full, Vec::new()));
    }
    let tokens = tokenize_command_line(trimmed);
    let first = tokens.first()?.clone();
    let inline = tokens[1..].to_vec();
    Some((first, inline))
}

fn unwrap_env_runner(
    bin: String,
    args: Vec<String>,
    home_dir: Option<&Path>,
    candidates: &mut Vec<LocalTargetCandidate>,
) -> Option<(String, Vec<String>)> {
    if path_basename_no_win_ext(&bin) != "env" {
        return Some((bin, args));
    }
    let mut i = 0;
    while i < args.len() {
        let arg = args[i].trim();
        if arg == "--" {
            i += 1;
            break;
        }
        if let Some((_, val_opt)) = split_flag_value(arg, &["-C", "--chdir"]) {
            let val = match val_opt {
                Some(v) => Some(v),
                None => {
                    i += 1;
                    args.get(i).map(String::as_str)
                }
            };
            if let Some(dir) = val {
                if let Some(cand) = make_local_candidate(dir, TargetKind::Directory, home_dir) {
                    candidates.push(cand);
                }
            }
            i += 1;
            continue;
        }
        if let Some((_, val_opt)) = split_flag_value(arg, &["-S", "--split-string"]) {
            let val = match val_opt {
                Some(v) => Some(v.to_string()),
                None => {
                    i += 1;
                    args.get(i).cloned()
                }
            };
            if let Some(split_str) = val {
                let mut expanded_args = tokenize_command_line(&split_str);
                if i + 1 < args.len() {
                    expanded_args.extend_from_slice(&args[i + 1..]);
                }
                return unwrap_env_runner(bin, expanded_args, home_dir, candidates);
            }
            return None;
        }
        if split_flag_value(arg, &["-u", "--unset"]).is_some() {
            if !arg.contains('=') {
                i += 1;
            }
            i += 1;
            continue;
        }
        if arg.starts_with('-') {
            i += 1;
            continue;
        }
        // Skip KEY=VALUE environment variable assignments.
        if arg.contains('=') && !is_absolute_local_path(arg) && !arg.starts_with("~/") {
            i += 1;
            continue;
        }
        break;
    }
    if i >= args.len() {
        return None;
    }
    Some((args[i].clone(), args[i + 1..].to_vec()))
}

fn is_known_unwrappable_runner(bin: &str) -> bool {
    let runner = normalize_runner_name(bin);
    matches!(
        runner.as_str(),
        "node"
            | "tsx"
            | "ts-node"
            | "jiti"
            | "bun"
            | "deno"
            | "python"
            | "uv"
            | "uvx"
            | "npm"
            | "pnpm"
            | "yarn"
            | "npx"
            | "bunx"
            | "ruby"
            | "perl"
            | "php"
            | "lua"
            | "rscript"
            | "julia"
            | "java"
            | "dotnet"
            | "cargo"
            | "sh"
            | "bash"
            | "zsh"
            | "fish"
            | "dash"
            | "pwsh"
            | "powershell"
    )
}

fn collect_python_candidates(
    args: &[String],
    base_dir: Option<&Path>,
    home_dir: Option<&Path>,
    out: &mut Vec<LocalTargetCandidate>,
) {
    let mut i = 0;
    let mut after_ddash = false;
    while i < args.len() {
        let arg = args[i].trim();
        if arg.is_empty() {
            i += 1;
            continue;
        }
        if !after_ddash {
            if arg == "--" {
                after_ddash = true;
                i += 1;
                continue;
            }
            if arg == "-" {
                return;
            }
            if arg == "-c" || arg == "-m" {
                return;
            }
            // Handle `-W <arg>` / `-W<arg>` and `-X <arg>` / `-X<arg>` BEFORE checking bundled
            // short flags for `c`/`m` (so `-Wonce` or `-Xtracemalloc` isn't mistaken for `-c`/`-m`).
            if arg == "-W" || arg == "-X" {
                i += 2;
                continue;
            }
            if arg.starts_with("-W") || arg.starts_with("-X") {
                i += 1;
                continue;
            }
            if split_flag_value(arg, &["--check-hash-based-pycs"]).is_some() {
                if !arg.contains('=') {
                    i += 1;
                }
                i += 1;
                continue;
            }
            if let Some(short) = arg.strip_prefix('-') {
                if !short.starts_with('-') && (short.contains('c') || short.contains('m')) {
                    return;
                }
                i += 1;
                continue;
            }
        }
        if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
            out.push(cand);
        } else if let Some(dir) = base_dir {
            let cleaned = arg.trim_matches(['"', '\'']);
            let expanded = expand_command_vars_with_home(cleaned, home_dir);
            if !contains_unresolved_template(&expanded)
                && (is_explicit_relative_path(&expanded) || is_script_filename(&expanded))
            {
                out.push(LocalTargetCandidate {
                    raw: cleaned.to_string(),
                    resolved: dir.join(&expanded),
                    kind: TargetKind::FileOrDir,
                });
            }
        }
        return;
    }
}

fn collect_uv_positional_target(
    target: &str,
    rest_args: &[String],
    base_dir: Option<&Path>,
    home_dir: Option<&Path>,
    out: &mut Vec<LocalTargetCandidate>,
) {
    if normalize_runner_name(target) == "python" {
        collect_python_candidates(rest_args, base_dir, home_dir, out);
        return;
    }
    if let Some(cand) = make_local_candidate(target, TargetKind::FileOrDir, home_dir) {
        out.push(cand);
    } else if let Some(dir) = base_dir {
        if dir.is_dir() {
            let cleaned = target.trim_matches(['"', '\'']);
            let expanded = expand_command_vars_with_home(cleaned, home_dir);
            if !contains_unresolved_template(&expanded)
                && (is_explicit_relative_path(&expanded) || is_script_filename(&expanded))
            {
                out.push(LocalTargetCandidate {
                    raw: cleaned.to_string(),
                    resolved: dir.join(&expanded),
                    kind: TargetKind::FileOrDir,
                });
            }
        }
    }
}

fn collect_runner_candidates(
    runner: &str,
    args: &[String],
    home_dir: Option<&Path>,
    out: &mut Vec<LocalTargetCandidate>,
) {
    // Never check host paths for container/remote runners.
    if matches!(
        runner,
        "docker"
            | "podman"
            | "ssh"
            | "kubectl"
            | "wsl"
            | "nerdctl"
            | "lima"
            | "limactl"
            | "multipass"
            | "vagrant"
    ) {
        return;
    }

    match runner {
        "node" | "tsx" | "ts-node" | "jiti" => {
            const FILE_PATH_FLAGS: &[&str] = &["--env-file", "--tsconfig", "-P", "--project"];
            const MODULE_PATH_FLAGS: &[&str] = &[
                "-r",
                "--require",
                "--import",
                "--loader",
                "--experimental-loader",
            ];
            const SKIP_VALUE_FLAGS: &[&str] = &[
                "--env-file-if-exists",
                "-C",
                "--conditions",
                "--cpu-prof-dir",
                "--heap-prof-dir",
                "--diagnostic-dir",
                "--redirect-warnings",
                "--input-type",
                "--title",
                "--watch-path",
                "--trace-event-categories",
                "--trace-event-file-pattern",
                "-I",
                "--icu-data-dir",
                "--openssl-config",
                "--tls-cipher-list",
            ];
            let script_kind = if runner == "node" {
                TargetKind::NodeScript
            } else {
                TargetKind::TsOrJsScript
            };
            let mut i = 0;
            let mut after_ddash = false;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if !after_ddash {
                    if arg == "--" {
                        after_ddash = true;
                        i += 1;
                        continue;
                    }
                    if split_flag_value(arg, &["-e", "--eval", "-p", "--print"]).is_some()
                        || matches!(arg, "-c" | "--check" | "-v" | "--version" | "-h" | "--help")
                    {
                        return;
                    }
                    if let Some((_, val_opt)) = split_flag_value(arg, FILE_PATH_FLAGS) {
                        let val = match val_opt {
                            Some(v) => Some(v),
                            None => {
                                i += 1;
                                args.get(i).map(String::as_str)
                            }
                        };
                        if let Some(v) = val {
                            if let Some(cand) =
                                make_local_candidate(v, TargetKind::FileOrDir, home_dir)
                            {
                                out.push(cand);
                            }
                        }
                        i += 1;
                        continue;
                    }
                    if let Some((_, val_opt)) = split_flag_value(arg, MODULE_PATH_FLAGS) {
                        let val = match val_opt {
                            Some(v) => Some(v),
                            None => {
                                i += 1;
                                args.get(i).map(String::as_str)
                            }
                        };
                        if let Some(v) = val {
                            if let Some(cand) = make_local_candidate(v, script_kind, home_dir) {
                                out.push(cand);
                            }
                        }
                        i += 1;
                        continue;
                    }
                    if split_flag_value(arg, SKIP_VALUE_FLAGS).is_some() {
                        if !arg.contains('=') {
                            i += 1;
                        }
                        i += 1;
                        continue;
                    }
                    if arg.starts_with('-') {
                        i += 1;
                        continue;
                    }
                }
                if let Some(cand) = make_local_candidate(arg, script_kind, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "bun" => {
            let mut base_dir: Option<PathBuf> = None;
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if split_flag_value(arg, &["-e", "--eval", "-p", "--print"]).is_some()
                    || matches!(arg, "x" | "exec")
                {
                    return;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, &["--cwd"]) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::Directory, home_dir)
                        {
                            base_dir = Some(cand.resolved.clone());
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if split_flag_value(
                    arg,
                    &[
                        "-c",
                        "--config",
                        "--env-file",
                        "-r",
                        "--preload",
                        "--tsconfig-override",
                        "--conditions",
                        "--define",
                        "--loader",
                        "--port",
                    ],
                )
                .is_some()
                {
                    if !arg.contains('=') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if arg == "run" {
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::TsOrJsScript, home_dir) {
                    out.push(cand);
                } else if let Some(ref dir) = base_dir {
                    if dir.is_dir() {
                        let cleaned = arg.trim_matches(['"', '\'']);
                        let expanded = expand_command_vars_with_home(cleaned, home_dir);
                        if !contains_unresolved_template(&expanded)
                            && (is_explicit_relative_path(&expanded)
                                || is_script_filename(&expanded))
                        {
                            out.push(LocalTargetCandidate {
                                raw: cleaned.to_string(),
                                resolved: dir.join(&expanded),
                                kind: TargetKind::TsOrJsScript,
                            });
                        }
                    }
                }
                return;
            }
        }
        "deno" => {
            let mut i = 0;
            let mut saw_run = false;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if !saw_run {
                    if arg == "run" {
                        saw_run = true;
                        i += 1;
                        continue;
                    }
                    if arg.starts_with('-') {
                        i += 1;
                        continue;
                    }
                    // Deno 2 allows direct script execution without `run` (e.g. `deno /path/server.ts`).
                    if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                        out.push(cand);
                    }
                    return;
                }
                if split_flag_value(
                    arg,
                    &[
                        "-c",
                        "--config",
                        "--import-map",
                        "--env-file",
                        "--cert",
                        "--ext",
                        "--location",
                        "--seed",
                        "--v8-flags",
                    ],
                )
                .is_some()
                {
                    if !arg.contains('=') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "python" => {
            collect_python_candidates(args, None, home_dir, out);
        }
        "uv" | "uvx" => {
            const DIR_FLAGS: &[&str] = &["--directory", "--project", "--working-dir"];
            const SPEC_PATH_FLAGS: &[&str] = &["--with-editable", "--from"];
            const SCRIPT_PATH_FLAGS: &[&str] = &["--script"];
            const SKIP_VALUE_FLAGS: &[&str] = &[
                "-p",
                "--python",
                "-w",
                "--with",
                "--with-requirements",
                "--extra",
                "--group",
                "--only-group",
                "--no-group",
                "--package",
                "--python-platform",
                "--python-version",
                "-c",
                "--constraint",
                "--build-constraint",
                "--override",
                "--exclude",
                "--config-file",
                "--cache-dir",
                "--index-url",
                "--extra-index-url",
                "--default-index",
                "--index",
                "-f",
                "--find-links",
                "--python-preference",
                "--link-mode",
                "--env-file",
                "--resolution",
                "--prerelease",
                "--exclude-newer",
                "-C",
                "--config-setting",
                "--refresh-package",
            ];
            let mut base_dir: Option<PathBuf> = None;
            let mut in_run = runner == "uvx";
            let mut in_tool = false;
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, DIR_FLAGS) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::Directory, home_dir)
                        {
                            base_dir = Some(cand.resolved.clone());
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, SPEC_PATH_FLAGS) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_uv_local_spec_candidate(v, home_dir) {
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, SCRIPT_PATH_FLAGS) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if split_flag_value(arg, SKIP_VALUE_FLAGS).is_some() {
                    if !arg.contains('=') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if arg == "-m" || arg == "--module" {
                    return;
                }
                if arg == "--" {
                    i += 1;
                    if i < args.len() {
                        collect_uv_positional_target(
                            args[i].trim(),
                            &args[i + 1..],
                            base_dir.as_deref(),
                            home_dir,
                            out,
                        );
                    }
                    return;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if !in_run {
                    if arg == "run" {
                        in_run = true;
                        i += 1;
                        continue;
                    }
                    if arg == "tool" && !in_tool {
                        in_tool = true;
                        i += 1;
                        continue;
                    }
                    // Other uv subcommands (pip, sync, venv, etc.) still checked `--directory` above.
                    return;
                }
                // First positional target after `uv run` / `uvx`
                collect_uv_positional_target(
                    arg,
                    &args[i + 1..],
                    base_dir.as_deref(),
                    home_dir,
                    out,
                );
                return;
            }
        }
        "npm" | "pnpm" | "yarn" => {
            let dir_flags: &[&str] = match runner {
                "npm" => &["--prefix"],
                "pnpm" => &["--dir", "-C"],
                _ => &["--cwd"],
            };
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg == "--" {
                    return;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, dir_flags) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::Directory, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                }
                i += 1;
            }
        }
        "npx" | "bunx" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if arg == "-c" || arg == "--call" {
                    return;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, &["-p", "--package"]) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, &["--prefix"]) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::Directory, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    i += 1;
                    continue;
                }
                if split_flag_value(arg, &["--cache", "--registry", "--userconfig"]).is_some() {
                    if !arg.contains('=') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "sh" | "bash" | "zsh" | "fish" | "dash" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if arg == "-c" {
                    return;
                }
                if arg == "-o" || arg == "+o" {
                    i += 2;
                    continue;
                }
                if let Some(short) = arg.strip_prefix('-') {
                    if !short.starts_with('-') && short.contains('c') {
                        return;
                    }
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "pwsh" | "powershell" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                let lower = arg.to_ascii_lowercase();
                if matches!(lower.as_str(), "-c" | "-command" | "-e" | "-encodedcommand") {
                    return;
                }
                if matches!(lower.as_str(), "-f" | "-file") {
                    if let Some(next) = args.get(i + 1) {
                        if let Some(cand) =
                            make_local_candidate(next, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    return;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "cmd" => {
            let mut i = 0;
            while i < args.len() {
                let lower = args[i].trim().to_ascii_lowercase();
                if lower == "/c" || lower == "/k" {
                    let rest = &args[i + 1..];
                    if rest.is_empty() {
                        return;
                    }
                    let has_shell_meta = rest.iter().any(|t| {
                        let tt = t.trim();
                        tt == "&"
                            || tt.contains("&&")
                            || tt.contains("||")
                            || tt.contains('|')
                            || tt.contains('>')
                            || tt.contains('<')
                    });
                    if has_shell_meta {
                        return;
                    }
                    let (inner_bin, inner_args) = if rest.len() == 1 {
                        let mut single = rest[0].trim();
                        // Windows `cmd /c ""C:\Program Files\nodejs\node.exe" "C:\mcp\index.js""`
                        if single.starts_with("\"\"")
                            && single.ends_with("\"\"")
                            && single.len() > 4
                        {
                            single = &single[1..single.len() - 1];
                        }
                        let toks = tokenize_command_line(single);
                        if toks.is_empty() {
                            return;
                        }
                        (toks[0].clone(), toks[1..].to_vec())
                    } else {
                        (rest[0].clone(), rest[1..].to_vec())
                    };
                    // If `inner_bin` is itself a local path (e.g. `cmd /c C:\tools\run.cmd` or
                    // `cmd /c C:\deleted\node.exe C:\ok\server.js`), verify it exists too.
                    if let Some(cand) =
                        make_local_candidate(&inner_bin, TargetKind::ExecutableOrFile, home_dir)
                    {
                        out.push(cand);
                    }
                    if is_known_unwrappable_runner(&inner_bin) {
                        let inner_runner = normalize_runner_name(&inner_bin);
                        collect_runner_candidates(&inner_runner, &inner_args, home_dir, out);
                    }
                    return;
                }
                i += 1;
            }
        }
        "ruby" | "perl" | "php" | "lua" | "rscript" | "julia" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg == "-e" || arg == "-r" || arg == "-E" {
                    return;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                    out.push(cand);
                }
                return;
            }
        }
        "java" => {
            const JAVA_VALUE_FLAGS: &[&str] = &[
                "-cp",
                "-classpath",
                "--class-path",
                "-p",
                "--module-path",
                "--add-modules",
                "--upgrade-module-path",
                "-m",
                "--module",
                "--describe-module",
                "-d",
            ];
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg.is_empty() {
                    i += 1;
                    continue;
                }
                if arg == "--" {
                    return;
                }
                if arg == "-jar" {
                    if let Some(next) = args.get(i + 1) {
                        if let Some(cand) =
                            make_local_candidate(next, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    return;
                }
                if split_flag_value(arg, JAVA_VALUE_FLAGS).is_some() {
                    if !arg.contains('=') {
                        i += 1;
                    }
                    i += 1;
                    continue;
                }
                if arg.starts_with('-') || arg.starts_with('@') {
                    i += 1;
                    continue;
                }
                // First positional is the main class; stop before app arguments.
                return;
            }
        }
        "dotnet" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg == "--" {
                    return;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, &["--project"]) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    return;
                }
                if arg.starts_with('-') {
                    i += 1;
                    continue;
                }
                if arg.to_ascii_lowercase().ends_with(".dll") {
                    if let Some(cand) = make_local_candidate(arg, TargetKind::FileOrDir, home_dir) {
                        out.push(cand);
                    }
                    return;
                }
                if arg == "run" {
                    i += 1;
                    continue;
                }
                return;
            }
        }
        "cargo" => {
            let mut i = 0;
            while i < args.len() {
                let arg = args[i].trim();
                if arg == "--" {
                    return;
                }
                if let Some((_, val_opt)) = split_flag_value(arg, &["--manifest-path"]) {
                    let val = match val_opt {
                        Some(v) => Some(v),
                        None => {
                            i += 1;
                            args.get(i).map(String::as_str)
                        }
                    };
                    if let Some(v) = val {
                        if let Some(cand) = make_local_candidate(v, TargetKind::FileOrDir, home_dir)
                        {
                            out.push(cand);
                        }
                    }
                    return;
                }
                i += 1;
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub(crate) fn extract_local_target_candidates(
    command: &str,
    args: Option<&[String]>,
    home_dir: Option<&Path>,
) -> Vec<LocalTargetCandidate> {
    let has_separate_args = args.is_some_and(|a| !a.is_empty());
    let Some((bin, mut combined_args)) =
        split_command_and_inline_args(command, has_separate_args, home_dir)
    else {
        return Vec::new();
    };
    if let Some(extra) = args {
        combined_args.extend(extra.iter().cloned());
    }
    let mut candidates = Vec::new();
    let Some((real_bin, real_args)) =
        unwrap_env_runner(bin, combined_args, home_dir, &mut candidates)
    else {
        return candidates;
    };
    let runner = normalize_runner_name(&real_bin);
    collect_runner_candidates(&runner, &real_args, home_dir, &mut candidates);
    candidates
}

fn is_unmounted_native_external_volume(path: &Path) -> bool {
    let Some(mp) = extract_external_mountpoint(path) else {
        return false;
    };
    let mp_str = mp.to_string_lossy();
    #[cfg(unix)]
    let native = mp_str.starts_with('/');
    #[cfg(windows)]
    let native = is_windows_drive_path(&mp_str) || is_windows_unc_path(&mp_str);

    native && !is_mountpoint_accessible(&mp)
}

fn has_implicit_script_extension(path: &Path, exts: &[&str]) -> bool {
    let raw = path.to_string_lossy();
    exts.iter()
        .any(|ext| Path::new(&format!("{raw}{ext}")).exists())
}

fn local_target_exists(candidate: &LocalTargetCandidate) -> bool {
    if is_unmounted_native_external_volume(&candidate.resolved) {
        return true;
    }
    match candidate.kind {
        TargetKind::Directory => candidate.resolved.is_dir(),
        TargetKind::FileOrDir => candidate.resolved.exists(),
        TargetKind::ExecutableOrFile => {
            candidate.resolved.exists() || path_exists_as_executable(&candidate.resolved)
        }
        TargetKind::NodeScript => {
            candidate.resolved.exists()
                || has_implicit_script_extension(
                    &candidate.resolved,
                    &[".js", ".mjs", ".cjs", ".json", ".node"],
                )
        }
        TargetKind::TsOrJsScript => {
            candidate.resolved.exists()
                || has_implicit_script_extension(
                    &candidate.resolved,
                    &[
                        ".ts", ".tsx", ".mts", ".cts", ".js", ".jsx", ".mjs", ".cjs", ".json",
                    ],
                )
        }
    }
}

pub(crate) fn diagnose_stdio_mcp_dead_link(
    command: &str,
    args: Option<&[String]>,
    home_dir: Option<&Path>,
) -> Option<DeadMcpReason> {
    if !command_exists_with_home(command, home_dir) {
        return Some(DeadMcpReason::CommandNotFound(command.to_string()));
    }

    let has_separate_args = args.is_some_and(|a| !a.is_empty());
    let (bin, mut combined_args) =
        split_command_and_inline_args(command, has_separate_args, home_dir)?;
    if let Some(extra) = args {
        combined_args.extend(extra.iter().cloned());
    }

    let mut candidates = Vec::new();
    let was_env = path_basename_no_win_ext(&bin) == "env";
    if let Some((real_bin, real_args)) =
        unwrap_env_runner(bin, combined_args, home_dir, &mut candidates)
    {
        if was_env && !command_exists_with_home(&real_bin, home_dir) {
            return Some(DeadMcpReason::CommandNotFound(real_bin));
        }

        let runner = normalize_runner_name(&real_bin);
        collect_runner_candidates(&runner, &real_args, home_dir, &mut candidates);
    }

    for cand in candidates {
        if !local_target_exists(&cand) {
            return Some(DeadMcpReason::MissingLocalTarget(cand.raw));
        }
    }

    None
}

fn extract_first_command_token(trimmed: &str) -> &str {
    if let Some(rest) = trimmed.strip_prefix('"') {
        if let Some(end) = rest.find('"') {
            return &rest[..end];
        }
        return rest;
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        if let Some(end) = rest.find('\'') {
            return &rest[..end];
        }
        return rest;
    }
    trimmed.split_whitespace().next().unwrap_or("")
}

fn push_versioned_bin_dirs(base: &Path, suffix: &str, out: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(base) else {
        return;
    };
    for entry in entries.flatten() {
        let candidate = if suffix.is_empty() {
            entry.path()
        } else {
            entry.path().join(suffix)
        };
        if candidate.is_dir() {
            out.push(candidate);
        }
    }
}

pub(crate) fn command_exists_with_home(cmd: &str, home_dir: Option<&Path>) -> bool {
    let trimmed = cmd.trim();
    if trimmed.is_empty() {
        return false;
    }

    let unquoted_full = trimmed.trim_matches(['"', '\'']);
    let expanded_full = expand_command_vars_with_home(unquoted_full, home_dir);
    let raw_path = Path::new(&expanded_full);
    if raw_path.is_absolute() && path_exists_as_executable(raw_path) {
        return true;
    }

    let first_tok = extract_first_command_token(trimmed);
    if first_tok.is_empty() {
        return false;
    }
    let bin = expand_command_vars_with_home(first_tok, home_dir);
    if bin.is_empty() {
        return false;
    }

    let path = Path::new(&bin);
    if path.is_absolute() {
        return path_exists_as_executable(path);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            if candidate_exists_in_dir(&dir, &bin) {
                return true;
            }
        }
    }

    let mut fallback_dirs = vec![
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/opt/homebrew/sbin"),
        PathBuf::from("/usr/local/bin"),
    ];
    for env_key in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(pf) = std::env::var_os(env_key) {
            fallback_dirs.push(PathBuf::from(pf).join("nodejs"));
        }
    }
    if let Some(local_app_data) = std::env::var_os("LOCALAPPDATA") {
        let lad = PathBuf::from(local_app_data);
        fallback_dirs.push(lad.join("Volta/bin"));
        fallback_dirs.push(lad.join("Programs/Microsoft VS Code/bin"));
        fallback_dirs.push(lad.join("Microsoft/WindowsApps"));
        push_versioned_bin_dirs(&lad.join("Programs/Python"), "", &mut fallback_dirs);
        push_versioned_bin_dirs(&lad.join("Programs/Python"), "Scripts", &mut fallback_dirs);
    }
    if let Some(app_data) = std::env::var_os("APPDATA") {
        fallback_dirs.push(PathBuf::from(app_data).join("Python/Scripts"));
    }
    if let Some(home) = home_dir.map(Path::to_path_buf).or_else(dirs::home_dir) {
        for rel in [
            ".local/bin",
            ".local/share/mise/shims",
            ".local/share/pnpm",
            "Library/pnpm",
            "AppData/Local/pnpm",
            "AppData/Roaming/npm",
            "AppData/Roaming/Python/Scripts",
            "AppData/Local/Microsoft/WinGet/Links",
            "AppData/Local/Volta/bin",
            "AppData/Local/Programs/Microsoft VS Code/bin",
            "AppData/Local/Microsoft/WindowsApps",
            "scoop/shims",
            ".npm-global/bin",
            ".yarn/bin",
            ".config/yarn/global/node_modules/.bin",
            ".cargo/bin",
            ".bun/bin",
            ".deno/bin",
            ".volta/bin",
            ".asdf/shims",
            ".pyenv/shims",
            ".pixi/bin",
            "go/bin",
        ] {
            fallback_dirs.push(home.join(rel));
        }
        push_versioned_bin_dirs(&home.join(".nvm/versions/node"), "bin", &mut fallback_dirs);
        push_versioned_bin_dirs(
            &home.join(".fnm/node-versions"),
            "installation/bin",
            &mut fallback_dirs,
        );
        push_versioned_bin_dirs(
            &home.join("Library/Application Support/fnm/node-versions"),
            "installation/bin",
            &mut fallback_dirs,
        );
        push_versioned_bin_dirs(
            &home.join("AppData/Roaming/fnm/node-versions"),
            "installation/bin",
            &mut fallback_dirs,
        );
        push_versioned_bin_dirs(
            &home.join("AppData/Local/Programs/Python"),
            "",
            &mut fallback_dirs,
        );
        push_versioned_bin_dirs(
            &home.join("AppData/Local/Programs/Python"),
            "Scripts",
            &mut fallback_dirs,
        );
    }

    fallback_dirs
        .iter()
        .any(|dir| candidate_exists_in_dir(dir, &bin))
}

fn detect_transport(
    transport: Option<&str>,
    typ: Option<&str>,
    url: Option<&str>,
    command: Option<&str>,
) -> McpTransport {
    if let Some(t) = transport.or(typ) {
        let lower = t.trim().to_ascii_lowercase();
        if lower == "sse" {
            return McpTransport::Sse;
        }
        if matches!(
            lower.as_str(),
            "http" | "streamable-http" | "streamable_http" | "remote"
        ) {
            return McpTransport::Http;
        }
        if matches!(lower.as_str(), "stdio" | "local") {
            return McpTransport::Stdio;
        }
    }
    if url.is_some() && command.is_none() {
        return McpTransport::Sse;
    }
    McpTransport::Stdio
}

fn extract_string_array(val: Option<&serde_json::Value>) -> Option<Vec<String>> {
    val.and_then(|v| v.as_array()).map(|arr| {
        arr.iter()
            .filter_map(|x| x.as_str().map(ToString::to_string))
            .collect()
    })
}

pub(crate) fn extract_server_spec(
    obj: &serde_json::Map<String, serde_json::Value>,
) -> (
    McpTransport,
    Option<String>,
    Option<Vec<String>>,
    Option<String>,
) {
    let url = obj
        .get("url")
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let (command, args) = match obj.get("command") {
        Some(serde_json::Value::String(s)) => {
            (Some(s.clone()), extract_string_array(obj.get("args")))
        }
        Some(serde_json::Value::Array(arr)) => {
            let parts: Vec<String> = arr
                .iter()
                .filter_map(|x| x.as_str().map(ToString::to_string))
                .collect();
            if parts.is_empty() {
                (None, extract_string_array(obj.get("args")))
            } else {
                let cmd = parts[0].clone();
                let tail = if parts.len() > 1 {
                    Some(parts[1..].to_vec())
                } else {
                    extract_string_array(obj.get("args"))
                };
                (Some(cmd), tail)
            }
        }
        Some(serde_json::Value::Object(cmd_obj)) => {
            let cmd = cmd_obj
                .get("path")
                .or_else(|| cmd_obj.get("command"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string);
            let args = extract_string_array(cmd_obj.get("args"))
                .or_else(|| extract_string_array(obj.get("args")));
            (cmd, args)
        }
        _ => (None, extract_string_array(obj.get("args"))),
    };

    let transport = detect_transport(
        obj.get("transport").and_then(|v| v.as_str()),
        obj.get("type").and_then(|v| v.as_str()),
        url.as_deref(),
        command.as_deref(),
    );

    (transport, command, args, url)
}

fn collect_server_map(
    servers: &serde_json::Map<String, serde_json::Value>,
    prefix: &[&str],
    out: &mut Vec<RawMcpServer>,
) {
    for (name, cfg) in servers {
        let Some(obj) = cfg.as_object() else {
            continue;
        };
        let (transport, command, args, url) = extract_server_spec(obj);
        let mut location_path: Vec<String> = prefix.iter().map(|s| (*s).to_string()).collect();
        location_path.push(name.clone());
        out.push(RawMcpServer {
            location_path,
            name: name.clone(),
            transport,
            command,
            args,
            url,
        });
    }
}

pub(crate) fn extract_mcp_servers_from_value(val: &serde_json::Value) -> Vec<RawMcpServer> {
    let mut out = Vec::new();

    for top_key in ["mcpServers", "mcp_servers", "context_servers"] {
        if let Some(servers) = val.get(top_key).and_then(|v| v.as_object()) {
            collect_server_map(servers, &[top_key], &mut out);
        }
    }

    if let Some(mcp_obj) = val.get("mcp").and_then(|v| v.as_object()) {
        let mut servers_is_nested_map = false;
        if let Some(servers_obj) = mcp_obj.get("servers").and_then(|v| v.as_object()) {
            let looks_like_single_server =
                servers_obj.contains_key("command") || servers_obj.contains_key("url");
            if !looks_like_single_server {
                servers_is_nested_map = true;
                collect_server_map(servers_obj, &["mcp", "servers"], &mut out);
            }
        }
        for (name, cfg) in mcp_obj {
            if servers_is_nested_map && name == "servers" {
                continue;
            }
            let Some(obj) = cfg.as_object() else {
                continue;
            };
            if !(obj.contains_key("command")
                || obj.contains_key("url")
                || obj.contains_key("type")
                || obj.contains_key("transport"))
            {
                continue;
            }
            let (transport, command, args, url) = extract_server_spec(obj);
            out.push(RawMcpServer {
                location_path: vec!["mcp".to_string(), name.clone()],
                name: name.clone(),
                transport,
                command,
                args,
                url,
            });
        }
    }

    if let Some(projects) = val.get("projects").and_then(|v| v.as_object()) {
        for (proj_path, proj_val) in projects {
            if let Some(servers) = proj_val.get("mcpServers").and_then(|v| v.as_object()) {
                collect_server_map(servers, &["projects", proj_path, "mcpServers"], &mut out);
            }
        }
    }

    if let Some(servers) = val.get("servers").and_then(|v| v.as_object()) {
        let looks_like_mcp_map = servers.values().any(|v| {
            v.as_object()
                .is_some_and(|o| o.contains_key("command") || o.contains_key("url"))
        });
        if looks_like_mcp_map {
            collect_server_map(servers, &["servers"], &mut out);
        }
    }

    out
}

fn extract_entries_from_json_value(
    val: &serde_json::Value,
    config_path: &Path,
    agent: &str,
) -> Vec<McpEntry> {
    let config_str = config_path.to_string_lossy().to_string();
    extract_mcp_servers_from_value(val)
        .into_iter()
        .map(|srv| McpEntry {
            name: srv.name,
            transport: srv.transport,
            command: srv.command,
            args: srv.args,
            url: srv.url,
            config_path: config_str.clone(),
            agent: agent.to_string(),
        })
        .collect()
}

pub(crate) fn infer_agent_from_path(config_path: &Path) -> String {
    let lower = config_path
        .to_string_lossy()
        .to_lowercase()
        .replace('\\', "/");
    for (needle, agent) in [
        ("roo-cline", "roo"),
        ("claude-dev", "cline"),
        ("kilocode", "kilocode"),
        (".claude", "claude"),
        ("/claude", "claude"),
        ("opencode", "opencode"),
        (".codex", "codex"),
        (".dsh", "dsh"),
        (".cursor", "cursor"),
        ("/cursor/", "cursor"),
        ("windsurf", "windsurf"),
        (".codeium", "windsurf"),
        (".gemini", "gemini"),
        ("antigravity", "gemini"),
        (".workbuddy", "workbuddy"),
        ("/workbuddy", "workbuddy"),
        (".kiro", "kiro"),
        ("/kiro", "kiro"),
        (".kimi", "kimi"),
        ("/kimi", "kimi"),
        (".qoder", "qoder"),
        ("/qoder", "qoder"),
        (".trae", "trae"),
        ("/trae", "trae"),
        (".continue", "continue"),
        (".copilot", "copilot"),
        (".zcode", "zcode"),
        ("/zcode", "zcode"),
        (".codebuddy", "codebuddy"),
        ("/codebuddy", "codebuddy"),
        (".devin", "devin"),
        ("/devin/", "devin"),
        ("/zed/", "zed"),
    ] {
        if lower.contains(needle) {
            return agent.to_string();
        }
    }

    if let Some(parent) = config_path.parent() {
        let mut cur = Some(parent);
        while let Some(dir) = cur {
            if let Some(name) = dir.file_name().and_then(|n| n.to_str()) {
                if name.starts_with('.') && name != ".config" {
                    return name.trim_start_matches('.').to_ascii_lowercase();
                }
                if dir
                    .parent()
                    .and_then(|p| p.file_name())
                    .and_then(|n| n.to_str())
                    == Some(".config")
                {
                    return name.to_ascii_lowercase();
                }
            }
            cur = dir.parent();
        }
    }
    "unknown".to_string()
}

pub fn parse_mcp_entries(config_path: &Path) -> Vec<McpEntry> {
    let Ok(raw) = fs::read_to_string(config_path) else {
        return Vec::new();
    };
    let lower = config_path.to_string_lossy().to_lowercase();
    let agent = infer_agent_from_path(config_path);

    if lower.ends_with(".toml") {
        if let Ok(val) = toml::from_str::<serde_json::Value>(&raw) {
            return extract_entries_from_json_value(&val, config_path, &agent);
        }
    } else if lower.ends_with(".yaml") || lower.ends_with(".yml") {
        if let Ok(val) = serde_yml::from_str::<serde_json::Value>(&raw) {
            return extract_entries_from_json_value(&val, config_path, &agent);
        }
    } else if lower.ends_with(".json") || lower.ends_with(".jsonc") {
        if let Ok(Some(val)) = jsonc_parser::parse_to_serde_value::<Option<serde_json::Value>>(
            &raw,
            &Default::default(),
        ) {
            return extract_entries_from_json_value(&val, config_path, &agent);
        }
    }

    Vec::new()
}

pub fn known_config_paths(ctx: &CleanerContext) -> Vec<PathBuf> {
    let mut paths = vec![
        ctx.home_dir.join(".claude/settings.json"),
        ctx.home_dir.join(".claude/settings.local.json"),
        ctx.home_dir.join(".claude.json"),
        ctx.home_dir.join(".config/opencode/opencode.jsonc"),
        ctx.home_dir.join(".config/opencode/opencode.json"),
        ctx.home_dir.join(".codex/config.toml"),
        ctx.home_dir.join(".dsh/settings.yaml"),
        ctx.home_dir.join(".dsh/settings.yml"),
        ctx.home_dir.join(".cursor/mcp.json"),
        ctx.home_dir.join(".codeium/windsurf/mcp_config.json"),
        ctx.home_dir.join(".windsurf/mcp.json"),
        ctx.home_dir.join(".gemini/antigravity/mcp_config.json"),
        ctx.home_dir.join(".gemini/settings.json"),
        ctx.home_dir.join(".kiro/settings/mcp.json"),
        ctx.home_dir.join(".kimi/mcp.json"),
        ctx.home_dir.join(".kimi-code/mcp.json"),
        ctx.home_dir.join(".kimi-work/mcp.json"),
        ctx.home_dir.join(".qoder/mcp.json"),
        ctx.home_dir.join(".qoder/settings.json"),
        ctx.home_dir.join(".qoder-cn/mcp.json"),
        ctx.home_dir.join(".qoder-cn/settings.json"),
        ctx.home_dir.join(".qoder.json"),
        ctx.home_dir.join(".workbuddy/mcp.json"),
        ctx.home_dir.join(".workbuddy-ai/mcp.json"),
        ctx.home_dir.join(".trae/mcp.json"),
        ctx.home_dir.join(".trae-cn/mcp.json"),
        ctx.home_dir.join(".continue/config.json"),
        ctx.home_dir.join(".copilot/mcp-config.json"),
        ctx.home_dir.join(".zcode/mcp.json"),
        ctx.home_dir.join(".codebuddy/mcp.json"),
        ctx.home_dir
            .join("Library/Application Support/Zed/settings.json"),
        ctx.home_dir.join(".config/zed/settings.json"),
        ctx.home_dir.join("AppData/Roaming/Zed/settings.json"),
    ];
    for variant in [
        "Claude",
        "Claude-3p",
        "Claude-kiro",
        "Claude-qoder-cn-3p",
        "Claude-wb-cn",
        "Claude-wb-cn-3p",
        "MultiClaude",
    ] {
        for dir in crate::targets::platform_support_dirs(ctx, variant) {
            paths.push(dir.join("claude_desktop_config.json"));
        }
    }
    paths.extend(custom_target_mcp_configs(ctx));
    paths.extend(discover_dynamic_mcp_configs(ctx));

    let mut seen = HashSet::new();
    paths.retain(|p| seen.insert(p.clone()));
    paths
}

pub fn scan_cold_caches(ctx: &CleanerContext) -> Vec<ColdCacheEntry> {
    collect_cold_caches(ctx)
}

const GENERIC_RUNNERS: &[&str] = &[
    "npx", "npm", "pnpm", "yarn", "bun", "bunx", "deno", "node", "python", "python3", "uv", "uvx",
    "pipx", "sh", "bash", "zsh", "docker",
];

fn strip_pkg_version(arg: &str) -> &str {
    if arg.starts_with("http://")
        || arg.starts_with("https://")
        || (arg.contains('/') && !arg.starts_with('@'))
    {
        return arg;
    }
    if let Some(rest) = arg.strip_prefix('@') {
        if let Some(slash_idx) = rest.find('/') {
            if let Some(at_idx) = rest[slash_idx..].find('@') {
                return &arg[..1 + slash_idx + at_idx];
            }
        }
        return arg;
    }
    arg.split('@').next().unwrap_or(arg)
}

fn extract_effective_arg_needles(args: &[String]) -> Vec<String> {
    let mut needles = Vec::new();
    for raw in args {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || matches!(
                trimmed,
                "exec" | "run" | "dlx" | "x" | "stdio" | "true" | "false"
            )
        {
            continue;
        }
        let stripped = strip_pkg_version(trimmed);
        if stripped.len() >= 3 {
            needles.push(stripped.to_string());
        }
        if stripped != trimmed && trimmed.len() >= 3 {
            needles.push(trimmed.to_string());
        }
    }
    needles
}

fn path_basename_no_win_ext(raw: &str) -> String {
    let trimmed = raw.trim().trim_matches(['"', '\'']);
    let base = trimmed
        .rsplit(['/', '\\'])
        .next()
        .unwrap_or(trimmed)
        .to_ascii_lowercase();
    for ext in [".exe", ".cmd", ".bat", ".ps1"] {
        if let Some(stripped) = base.strip_suffix(ext) {
            return stripped.to_string();
        }
    }
    base
}

fn entry_matches_process_cmd(entry: &McpEntry, proc_cmd: &str) -> bool {
    let Some(cmd_raw) = entry.command.as_deref() else {
        return false;
    };
    let cmd_str = cmd_raw.trim().trim_matches(['"', '\'']);
    if cmd_str.is_empty() {
        return false;
    }
    let basename = path_basename_no_win_ext(cmd_str);
    let is_generic = GENERIC_RUNNERS.contains(&basename.as_str());
    let proc_norm = proc_cmd.replace('\\', "/").to_ascii_lowercase();

    let effective_args = entry
        .args
        .as_deref()
        .map(extract_effective_arg_needles)
        .unwrap_or_default();

    if is_generic && !effective_args.is_empty() {
        return effective_args.iter().any(|needle| {
            let needle_norm = needle.replace('\\', "/").to_ascii_lowercase();
            proc_norm.contains(&needle_norm)
        });
    }

    let cmd_norm = cmd_str.replace('\\', "/").to_ascii_lowercase();
    if proc_norm.contains(&cmd_norm) {
        return true;
    }

    if !is_generic && basename.len() >= 4 {
        let first_tok = extract_first_command_token(proc_cmd.trim());
        if !first_tok.is_empty() && path_basename_no_win_ext(first_tok) == basename {
            return true;
        }
    }

    false
}

#[cfg(windows)]
fn is_windows_orphan_process(sys: &System, proc_info: &sysinfo::Process) -> bool {
    let Some(parent_pid) = proc_info.parent() else {
        return false;
    };
    let ppid = parent_pid.as_u32();
    if ppid <= 4 {
        return false;
    }
    match sys.process(parent_pid) {
        None => true,
        Some(parent_proc) => parent_proc.start_time() > proc_info.start_time(),
    }
}

pub fn scan_orphan_mcp_processes(entries: &[McpEntry]) -> Vec<McpProcessInfo> {
    let stdio_entries: Vec<&McpEntry> = entries
        .iter()
        .filter(|e| {
            e.transport == McpTransport::Stdio
                && e.command.as_deref().is_some_and(|c| !c.is_empty())
        })
        .collect();

    let mut sys = System::new_with_specifics(
        RefreshKind::nothing().with_processes(
            ProcessRefreshKind::nothing()
                .with_cmd(UpdateKind::Always)
                .with_memory(),
        ),
    );
    sys.refresh_processes_specifics(
        sysinfo::ProcessesToUpdate::All,
        true,
        ProcessRefreshKind::nothing()
            .with_cmd(UpdateKind::Always)
            .with_memory(),
    );

    let mut orphans = Vec::new();
    for (pid, proc_info) in sys.processes() {
        let ppid = proc_info.parent().map(|p| p.as_u32()).unwrap_or(0);
        #[cfg(unix)]
        let is_orphan_parent = ppid == 1;
        #[cfg(windows)]
        let is_orphan_parent = is_windows_orphan_process(&sys, proc_info);
        if !is_orphan_parent {
            continue;
        }
        let cmd_parts: Vec<String> = proc_info
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy().to_string())
            .collect();
        let command = if cmd_parts.is_empty() {
            proc_info.name().to_string_lossy().to_string()
        } else {
            cmd_parts.join(" ")
        };

        let matched = stdio_entries
            .iter()
            .find(|e| entry_matches_process_cmd(e, &command));

        let lower_cmd = command.to_ascii_lowercase();
        let is_remote_service = lower_cmd.contains("--port")
            || lower_cmd.contains("sse")
            || lower_cmd.contains("streamable-http");
        let by_marker = !is_remote_service
            && (((lower_cmd.contains("@modelcontextprotocol")
                || lower_cmd.contains("mcp-server"))
                && lower_cmd.contains("stdio"))
                || lower_cmd.contains("fastmcp")
                || lower_cmd.contains("mcp-proxy"));

        if matched.is_some() || by_marker {
            orphans.push(McpProcessInfo {
                pid: pid.as_u32(),
                ppid,
                rss_kb: proc_info.memory() / 1024,
                state: format!("{:?}", proc_info.status()),
                command,
                matched_name: matched.map(|m| m.name.clone()),
                matched_agent: matched.map(|m| m.agent.clone()),
                is_orphan: true,
            });
        }
    }
    orphans
}

pub fn audit_mcp(ctx: &CleanerContext) -> McpAuditReport {
    let mut entries = Vec::new();
    for path in known_config_paths(ctx) {
        entries.extend(parse_mcp_entries(&path));
    }

    let dead_links: Vec<McpEntry> = entries
        .iter()
        .filter(|e| e.transport == McpTransport::Stdio)
        .filter(|e| {
            e.command.as_deref().is_some_and(|c| {
                diagnose_stdio_mcp_dead_link(c, e.args.as_deref(), Some(&ctx.home_dir)).is_some()
            })
        })
        .cloned()
        .collect();

    let mut groups: HashMap<String, Vec<McpEntry>> = HashMap::new();
    let mut by_name: HashMap<String, Vec<McpEntry>> = HashMap::new();
    for entry in &entries {
        let target = entry
            .command
            .as_deref()
            .or(entry.url.as_deref())
            .unwrap_or("");
        let key = format!("{}::{target}", entry.name);
        groups.entry(key).or_default().push(entry.clone());
        by_name
            .entry(entry.name.clone())
            .or_default()
            .push(entry.clone());
    }

    let duplicates: Vec<Vec<McpEntry>> = groups
        .into_values()
        .filter(|group| {
            let agents: HashSet<&str> = group.iter().map(|e| e.agent.as_str()).collect();
            agents.len() > 1
        })
        .collect();

    // Detect cross-agent MCP entries sharing the same server name but differing in command/args/url.
    type McpSig<'a> = (
        &'a str,
        Option<&'a str>,
        Option<&'a [String]>,
        Option<&'a str>,
    );
    let conflicts: Vec<Vec<McpEntry>> = by_name
        .into_values()
        .filter(|group| {
            let agents: HashSet<&str> = group.iter().map(|e| e.agent.as_str()).collect();
            if agents.len() <= 1 {
                return false;
            }
            let sigs: HashSet<McpSig<'_>> = group
                .iter()
                .map(|e| {
                    let t = match e.transport {
                        McpTransport::Stdio => "stdio",
                        McpTransport::Sse => "sse",
                        McpTransport::Http => "http",
                    };
                    (t, e.command.as_deref(), e.args.as_deref(), e.url.as_deref())
                })
                .collect();
            sigs.len() > 1
        })
        .collect();

    let orphan_processes = if ctx.skip_system_processes {
        Vec::new()
    } else {
        scan_orphan_mcp_processes(&entries)
    };

    let cold_caches = scan_cold_caches(ctx);

    McpAuditReport {
        entries,
        dead_links,
        duplicates,
        conflicts,
        orphan_processes,
        cold_caches,
    }
}

fn is_pid_alive(pid: u32) -> bool {
    let mut sys = System::new();
    sys.refresh_processes(
        sysinfo::ProcessesToUpdate::Some(&[Pid::from_u32(pid)]),
        false,
    );
    sys.process(Pid::from_u32(pid)).is_some()
}

pub fn kill_orphan_process(pid: u32) -> KillProcessResult {
    if !is_pid_alive(pid) {
        return KillProcessResult {
            pid,
            success: true,
            method: "already_gone".to_string(),
        };
    }

    #[cfg(unix)]
    {
        let _ = Command::new("kill")
            .args(["-TERM", &pid.to_string()])
            .status();
        thread::sleep(Duration::from_millis(1500));

        if !is_pid_alive(pid) {
            return KillProcessResult {
                pid,
                success: true,
                method: "SIGTERM".to_string(),
            };
        }

        let _ = Command::new("kill")
            .args(["-KILL", &pid.to_string()])
            .status();
        thread::sleep(Duration::from_millis(200));

        KillProcessResult {
            pid,
            success: !is_pid_alive(pid),
            method: "SIGKILL".to_string(),
        }
    }

    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let _ = Command::new("taskkill")
            .args(["/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        thread::sleep(Duration::from_millis(500));
        if !is_pid_alive(pid) {
            return KillProcessResult {
                pid,
                success: true,
                method: "SIGTERM".to_string(),
            };
        }
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .creation_flags(CREATE_NO_WINDOW)
            .status();
        thread::sleep(Duration::from_millis(200));
        KillProcessResult {
            pid,
            success: !is_pid_alive(pid),
            method: "SIGKILL".to_string(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk_entry(command: &str, args: Vec<&str>) -> McpEntry {
        McpEntry {
            name: "test".to_string(),
            transport: McpTransport::Stdio,
            command: Some(command.to_string()),
            args: if args.is_empty() {
                None
            } else {
                Some(args.into_iter().map(ToString::to_string).collect())
            },
            url: None,
            config_path: "/tmp/mcp.json".to_string(),
            agent: "test".to_string(),
        }
    }

    #[test]
    fn test_entry_matches_process_cmd_precision() {
        let npx_entry = mk_entry(
            "npx",
            vec![
                "-y",
                "mcp-proxy-for-aws@latest",
                "https://aws-mcp.us-east-1.api.aws/mcp",
            ],
        );
        assert!(entry_matches_process_cmd(
            &npx_entry,
            "node /Users/erhu/.npm/_npx/abc/node_modules/.bin/mcp-proxy-for-aws"
        ));
        assert!(!entry_matches_process_cmd(&npx_entry, "npx -y other-pkg"));

        let node_entry = mk_entry(
            "node",
            vec!["/Users/erhu/.local/mcp/desktop-commander/dist/index.js"],
        );
        assert!(entry_matches_process_cmd(
            &node_entry,
            "node /Users/erhu/.local/mcp/desktop-commander/dist/index.js"
        ));
        assert!(!entry_matches_process_cmd(
            &node_entry,
            "node /Users/erhu/my-web-app/server.js"
        ));

        let bin_entry = mk_entry("/Users/erhu/.dbx/bin/dbx-mcp", vec![]);
        assert!(entry_matches_process_cmd(
            &bin_entry,
            "/Users/erhu/.dbx/bin/dbx-mcp --stdio"
        ));
        assert!(entry_matches_process_cmd(&bin_entry, "dbx-mcp --stdio"));

        let win_npx_entry = mk_entry("npx.cmd", vec!["-y", "@scope\\pkg-mcp"]);
        assert!(entry_matches_process_cmd(
            &win_npx_entry,
            r"C:\Program Files\nodejs\node.exe C:\Users\Alice\AppData\Local\npm-cache\_npx\123\node_modules\@scope\pkg-mcp\dist\index.js"
        ));
        let win_bin_entry = mk_entry(r"C:\Program Files\nodejs\node.exe", vec![]);
        assert!(entry_matches_process_cmd(
            &win_bin_entry,
            r#""c:\program files\nodejs\node.exe" --stdio"#
        ));
    }

    fn svec(items: &[&str]) -> Vec<String> {
        items.iter().map(|s| (*s).to_string()).collect()
    }

    #[test]
    fn test_extract_local_target_candidates_unix_and_windows() {
        let home = Path::new("/Users/tester");

        // Node script + flags + Windows exe + home expansion
        let cands = extract_local_target_candidates(
            "node",
            Some(&svec(&[
                "--inspect",
                "--enable-source-maps",
                "/opt/mcp/dist/index.js",
                "--port",
                "8080",
            ])),
            Some(home),
        );
        assert_eq!(cands.len(), 1);
        assert_eq!(cands[0].resolved, PathBuf::from("/opt/mcp/dist/index.js"));
        assert_eq!(cands[0].kind, TargetKind::NodeScript);

        let win_node = extract_local_target_candidates(
            r"C:\Program Files\nodejs\node.exe",
            Some(&svec(&[r"C:\Users\Alice\mcp\server.mjs"])),
            Some(home),
        );
        assert_eq!(win_node.len(), 1);
        assert_eq!(
            win_node[0].resolved,
            PathBuf::from(r"C:\Users\Alice\mcp\server.mjs")
        );

        let tilde_py = extract_local_target_candidates(
            "python3.12",
            Some(&svec(&["-u", "~/mcp/server.py", "--stdio"])),
            Some(home),
        );
        assert_eq!(tilde_py.len(), 1);
        assert_eq!(tilde_py[0].resolved, home.join("mcp/server.py"));

        // uv --directory + --project + uvx --from
        let uv_cands = extract_local_target_candidates(
            "uv",
            Some(&svec(&[
                "--directory",
                "/Users/tester/deleted-mcp",
                "run",
                "server.py",
            ])),
            Some(home),
        );
        assert_eq!(uv_cands.len(), 1);
        assert_eq!(
            uv_cands[0].resolved,
            PathBuf::from("/Users/tester/deleted-mcp")
        );
        assert_eq!(uv_cands[0].kind, TargetKind::Directory);

        let uv_eq = extract_local_target_candidates(
            "uv.exe",
            Some(&svec(&[
                "run",
                r"--project=D:\repos\mcp-srv",
                "python",
                "-m",
                "mcp_srv",
            ])),
            Some(home),
        );
        assert_eq!(uv_eq.len(), 1);
        assert_eq!(uv_eq[0].resolved, PathBuf::from(r"D:\repos\mcp-srv"));
        assert_eq!(uv_eq[0].kind, TargetKind::Directory);

        let uvx_local = extract_local_target_candidates(
            "uvx",
            Some(&svec(&["--from", "/opt/local-mcp", "my-mcp"])),
            Some(home),
        );
        assert_eq!(uvx_local.len(), 1);
        assert_eq!(uvx_local[0].resolved, PathBuf::from("/opt/local-mcp"));

        // Windows cmd /c unwrapping
        let win_cmd = extract_local_target_candidates(
            "cmd.exe",
            Some(&svec(&["/c", "node", r"C:\tools\deleted-mcp\index.js"])),
            Some(home),
        );
        assert_eq!(win_cmd.len(), 1);
        assert_eq!(
            win_cmd[0].resolved,
            PathBuf::from(r"C:\tools\deleted-mcp\index.js")
        );

        // env wrapper
        let env_wrap = extract_local_target_candidates(
            "/usr/bin/env",
            Some(&svec(&[
                "NODE_ENV=production",
                "node",
                "/opt/env-mcp/index.js",
            ])),
            Some(home),
        );
        assert_eq!(env_wrap.len(), 1);
        assert_eq!(env_wrap[0].resolved, PathBuf::from("/opt/env-mcp/index.js"));

        // pnpm / npm / yarn dir flags
        let pnpm_dir = extract_local_target_candidates(
            "pnpm",
            Some(&svec(&["--dir", "/opt/pnpm-mcp", "start"])),
            Some(home),
        );
        assert_eq!(pnpm_dir.len(), 1);
        assert_eq!(pnpm_dir[0].kind, TargetKind::Directory);

        // Inline args inside command string
        let inline =
            extract_local_target_candidates("node /opt/inline-mcp/server.js", None, Some(home));
        assert_eq!(inline.len(), 1);
        assert_eq!(
            inline[0].resolved,
            PathBuf::from("/opt/inline-mcp/server.js")
        );

        // pwsh -File & UNC path
        let pwsh_unc = extract_local_target_candidates(
            "pwsh",
            Some(&svec(&[
                "-NoProfile",
                "-File",
                r"\\fileserver\share\mcp\run.ps1",
            ])),
            Some(home),
        );
        assert_eq!(pwsh_unc.len(), 1);
        assert_eq!(
            pwsh_unc[0].resolved,
            PathBuf::from(r"\\fileserver\share\mcp\run.ps1")
        );
    }

    #[test]
    fn test_extract_local_target_candidates_no_false_positives() {
        let home = Path::new("/Users/tester");

        // Inline code / module execution
        assert!(extract_local_target_candidates(
            "node",
            Some(&svec(&["-e", "console.log('/not/a/file')"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "python3",
            Some(&svec(&[
                "-m",
                "mcp_server_git",
                "--repository",
                "/nonexistent/repo"
            ])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "python3",
            Some(&svec(&["-c", "import sys"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "sh",
            Some(&svec(&["-c", "echo /nonexistent/path"])),
            Some(home)
        )
        .is_empty());

        // Remote npm / PyPI / Deno registry packages
        assert!(extract_local_target_candidates(
            "npx",
            Some(&svec(&[
                "-y",
                "@modelcontextprotocol/server-filesystem",
                "/some/workspace"
            ])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "uvx",
            Some(&svec(&["mcp-server-fetch", "--user-agent=test"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "uvx",
            Some(&svec(&[
                "--from",
                "git+https://github.com/org/repo",
                "my-mcp"
            ])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "deno",
            Some(&svec(&["run", "-A", "npm:@scope/mcp-server"])),
            Some(home)
        )
        .is_empty());

        // Container / remote runners
        assert!(extract_local_target_candidates(
            "docker",
            Some(&svec(&["run", "-i", "--rm", "mcp/sqlite", "/data/test.db"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "ssh",
            Some(&svec(&["user@host", "/opt/remote/mcp"])),
            Some(home)
        )
        .is_empty());

        // Unresolved template variables
        assert!(extract_local_target_candidates(
            "node",
            Some(&svec(&["${workspaceFolder}/dist/server.js"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "node",
            Some(&svec(&["${CLAUDE_PLUGIN_ROOT}/dist/server.js"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "python",
            Some(&svec(&["$PROJECT_ROOT/server.py"])),
            Some(home)
        )
        .is_empty());
        assert!(extract_local_target_candidates(
            "node",
            Some(&svec(&[r"%UNSET_CUSTOM_DIR%\server.js"])),
            Some(home)
        )
        .is_empty());

        // Relative path without known base dir
        assert!(extract_local_target_candidates(
            "node",
            Some(&svec(&["./dist/index.js"])),
            Some(home)
        )
        .is_empty());
    }

    #[test]
    fn test_diagnose_stdio_mcp_dead_link_live_and_dead_targets() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path();

        // Create fake runner binaries so tests are 100% hermetic across macOS/Linux/Windows.
        let bin_dir = home.join("bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let make_fake_bin = |name: &str| {
            #[cfg(windows)]
            let fname = format!("{name}.exe");
            #[cfg(not(windows))]
            let fname = name.to_string();
            let p = bin_dir.join(fname);
            fs::write(&p, "stub").unwrap();
            p.to_string_lossy().to_string()
        };
        let fake_node = make_fake_bin("node");
        let fake_python = make_fake_bin("python3");
        let fake_uv = make_fake_bin("uv");

        let alive_js = home.join("mcp/alive.js");
        fs::create_dir_all(alive_js.parent().unwrap()).unwrap();
        fs::write(&alive_js, "console.log('ok')").unwrap();
        let missing_js = home.join("mcp/deleted.js");

        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&[alive_js.to_string_lossy().to_string()]),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&[missing_js.to_string_lossy().to_string()]),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_js.to_string_lossy().to_string()
            ))
        );

        // Home-relative ~/ expansion against sandbox home_dir
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&["~/mcp/alive.js".to_string()]),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_python,
                Some(&["~/mcp/missing.py".to_string()]),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                "~/mcp/missing.py".to_string()
            ))
        );

        // uv --directory existing vs missing, and existing dir with missing relative .py vs console script
        let uv_proj = home.join("uv-proj");
        fs::create_dir_all(&uv_proj).unwrap();
        fs::write(uv_proj.join("server.py"), "print('hi')").unwrap();
        let uv_missing_dir = home.join("uv-deleted");

        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "--directory",
                    &uv_proj.to_string_lossy(),
                    "run",
                    "server.py"
                ])),
                Some(home)
            ),
            None
        );
        // Console script entry point inside existing uv project must NOT be flagged
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "--directory",
                    &uv_proj.to_string_lossy(),
                    "run",
                    "my-console-entry"
                ])),
                Some(home)
            ),
            None
        );
        // Missing relative .py inside existing uv project IS detected
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "--directory",
                    &uv_proj.to_string_lossy(),
                    "run",
                    "gone.py"
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget("gone.py".to_string()))
        );
        // Missing --directory itself IS detected
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "--directory",
                    &uv_missing_dir.to_string_lossy(),
                    "run",
                    "my-mcp"
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                uv_missing_dir.to_string_lossy().to_string()
            ))
        );

        // Unmounted external volume on Unix must be protected
        #[cfg(unix)]
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&["/Volumes/UnmountedDrive_XYZ_999/mcp/server.js".to_string()]),
                Some(home)
            ),
            None
        );
    }

    #[test]
    fn test_argument_dead_link_edge_cases_and_false_positive_guards() {
        let tmp = tempfile::TempDir::new().unwrap();
        let home = tmp.path();

        let bin_dir = home.join(".local/bin");
        fs::create_dir_all(&bin_dir).unwrap();
        let make_fake_bin = |name: &str| {
            #[cfg(windows)]
            let fname = format!("{name}.exe");
            #[cfg(not(windows))]
            let fname = name.to_string();
            let p = bin_dir.join(fname);
            fs::write(&p, "stub").unwrap();
            p.to_string_lossy().to_string()
        };
        let fake_node = make_fake_bin("node");
        let fake_tsx = make_fake_bin("tsx");
        let fake_bun = make_fake_bin("bun");
        let fake_deno = make_fake_bin("deno");
        let fake_python = make_fake_bin("python3");
        let fake_uv = make_fake_bin("uv");
        let fake_uvx = make_fake_bin("uvx");
        let fake_npm = make_fake_bin("npm");
        let fake_pnpm = make_fake_bin("pnpm");
        let fake_cargo = make_fake_bin("cargo");
        let fake_java = make_fake_bin("java");
        let _sandbox_tool = make_fake_bin("my-sandbox-mcp-tool");

        // command_exists_with_home resolves tools inside sandbox home_dir/.local/bin
        assert!(command_exists_with_home("my-sandbox-mcp-tool", Some(home)));

        let mcp_dir = home.join("mcp");
        fs::create_dir_all(&mcp_dir).unwrap();
        let alive_js = mcp_dir.join("server.js");
        let alive_ts = mcp_dir.join("ts_server.ts");
        fs::write(&alive_js, "console.log('ok')").unwrap();
        fs::write(&alive_ts, "console.log('ts ok')").unwrap();
        let missing_js = mcp_dir.join("missing.js");
        let missing_py = mcp_dir.join("missing.py");
        let missing_ts = mcp_dir.join("missing.ts");
        let missing_env = mcp_dir.join("missing.env");

        // 1. node --env-file-if-exists must NOT cause a false positive when optional .env is absent
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&svec(&[
                    "--env-file-if-exists",
                    &missing_env.to_string_lossy(),
                    &alive_js.to_string_lossy(),
                ])),
                Some(home)
            ),
            None
        );

        // 2. node / tsx extensionless scripts must NOT cause false positives when .js / .ts exists
        let extensionless_js = mcp_dir.join("server");
        let extensionless_ts = mcp_dir.join("ts_server");
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&[extensionless_js.to_string_lossy().to_string()]),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_tsx,
                Some(&[extensionless_ts.to_string_lossy().to_string()]),
                Some(home)
            ),
            None
        );
        // Extensionless missing script IS still detected
        let extensionless_missing = mcp_dir.join("nonexistent_entry");
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&[extensionless_missing.to_string_lossy().to_string()]),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                extensionless_missing.to_string_lossy().to_string()
            ))
        );

        // 3. node / bun --eval=... must NOT treat trailing process.argv paths as scripts
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_node,
                Some(&svec(&[
                    "--eval=console.log(1)",
                    &missing_js.to_string_lossy()
                ])),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_bun,
                Some(&svec(&["--eval=1", &missing_ts.to_string_lossy()])),
                Some(home)
            ),
            None
        );

        // 4. python attached -Wonce / -Xtracemalloc must NOT be misclassified as -c/-m
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_python,
                Some(&svec(&["-Wonce", &missing_py.to_string_lossy()])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_py.to_string_lossy().to_string()
            ))
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_python,
                Some(&svec(&["-Xtracemalloc", &missing_py.to_string_lossy()])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_py.to_string_lossy().to_string()
            ))
        );

        // 5. uv -w / --extra / -- / PEP 508 [extras]
        let uv_proj = home.join("uv-pkg");
        fs::create_dir_all(&uv_proj).unwrap();
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "run",
                    "-w",
                    "fastmcp",
                    &missing_py.to_string_lossy()
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_py.to_string_lossy().to_string()
            ))
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "run",
                    "--extra",
                    "stdio",
                    &missing_py.to_string_lossy()
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_py.to_string_lossy().to_string()
            ))
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uv,
                Some(&svec(&[
                    "--directory",
                    &uv_proj.to_string_lossy(),
                    "run",
                    "--",
                    "python",
                    "./gone.py",
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget("./gone.py".to_string()))
        );
        // uvx --from /existing/pkg[stdio] must NOT flag PEP 508 extras as missing path
        let uv_with_extras = format!("{}[stdio]", uv_proj.to_string_lossy());
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_uvx,
                Some(&svec(&["--from", &uv_with_extras, "my-mcp"])),
                Some(home)
            ),
            None
        );

        // 6. npm / pnpm / cargo / java must stop before `--` or main class app args
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_npm,
                Some(&svec(&["run", "mcp-server", "--", "--prefix", "/api/v1"])),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_pnpm,
                Some(&svec(&["exec", "my-mcp", "--", "-C", "/virtual/dir"])),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_cargo,
                Some(&svec(&[
                    "run",
                    "--",
                    "--manifest-path",
                    "/virtual/Cargo.toml"
                ])),
                Some(home)
            ),
            None
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_java,
                Some(&svec(&[
                    "-cp",
                    "/app.jar",
                    "com.example.McpMain",
                    "-jar",
                    "/virtual/app.jar"
                ])),
                Some(home)
            ),
            None
        );

        // 7. Deno 2 direct script & Bun --cwd relative script
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_deno,
                Some(&[missing_ts.to_string_lossy().to_string()]),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_ts.to_string_lossy().to_string()
            ))
        );
        assert_eq!(
            diagnose_stdio_mcp_dead_link(
                &fake_bun,
                Some(&svec(&[
                    "--cwd",
                    &mcp_dir.to_string_lossy(),
                    "run",
                    "./missing.ts"
                ])),
                Some(home)
            ),
            Some(DeadMcpReason::MissingLocalTarget(
                "./missing.ts".to_string()
            ))
        );

        // 8. cmd /c direct local script, double-quoted Windows command, env -S, interior-quoted command
        let cmd_direct = extract_local_target_candidates(
            "cmd.exe",
            Some(&svec(&["/c", r"C:\tools\deleted-mcp\run.cmd"])),
            Some(home),
        );
        assert_eq!(cmd_direct.len(), 1);
        assert_eq!(
            cmd_direct[0].resolved,
            PathBuf::from(r"C:\tools\deleted-mcp\run.cmd")
        );

        let cmd_double_quoted = extract_local_target_candidates(
            "cmd.exe",
            Some(&svec(&[
                "/c",
                r#"""C:\Program Files\nodejs\node.exe" "C:\My MCP\deleted.js"""#,
            ])),
            Some(home),
        );
        assert_eq!(cmd_double_quoted.len(), 2);
        assert_eq!(
            cmd_double_quoted[0].resolved,
            PathBuf::from(r"C:\Program Files\nodejs\node.exe")
        );
        assert_eq!(
            cmd_double_quoted[1].resolved,
            PathBuf::from(r"C:\My MCP\deleted.js")
        );

        let env_split = extract_local_target_candidates(
            "/usr/bin/env",
            Some(&svec(&["-S", "NODE_ENV=prod node /opt/missing/index.js"])),
            Some(home),
        );
        assert_eq!(env_split.len(), 1);
        assert_eq!(
            env_split[0].resolved,
            PathBuf::from("/opt/missing/index.js")
        );

        let quoted_cmd = format!(r#""{fake_node}" "{}""#, missing_js.to_string_lossy());
        assert_eq!(
            diagnose_stdio_mcp_dead_link(&quoted_cmd, Some(&svec(&["--stdio"])), Some(home)),
            Some(DeadMcpReason::MissingLocalTarget(
                missing_js.to_string_lossy().to_string()
            ))
        );
    }
}
