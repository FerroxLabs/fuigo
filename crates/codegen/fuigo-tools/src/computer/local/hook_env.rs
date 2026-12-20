use std::collections::HashMap;
use std::ffi::OsString;

use crate::computer::types::HookExportIssues;

/// One variable an env block exports: its name and value (`None`: exported without one).
pub(super) type EnvEntry = (Vec<u8>, Option<Vec<u8>>);

#[derive(Default)]
pub(super) struct HookExports(pub HashMap<Vec<u8>, Option<Vec<u8>>>);

impl HookExports {
    pub fn parse(&mut self, script: &str) -> HookExportIssues {
        let mut issues = HookExportIssues::default();
        for words in shell_commands(script.as_bytes()) {
            let Some(words) = words else {
                issues.dropped = true;
                continue;
            };
            let Some((verb, args)) = words.split_first() else {
                continue;
            };
            if verb.starts_with(b"#") {
                continue;
            }
            let entries = match verb.as_slice() {
                b"unset" if !args.is_empty() && args.iter().all(|arg| is_env_name(arg)) => {
                    Some(args.iter().map(|name| (name.clone(), None)).collect())
                }
                b"export" | b"declare" | b"typeset" => export_words(args)
                    .filter(|entries| entries.iter().all(|(_, value)| value.is_some())),
                _ if words.iter().all(|arg| arg.contains(&b'=')) => export_words(&words),
                _ => None,
            };
            let Some(entries) = entries else {
                issues.dropped = true;
                continue;
            };
            for (name, value) in entries {
                if is_denied_env_name(&name) {
                    issues.denied = true;
                } else if value.as_ref().is_some_and(|v| os_string(v).is_none()) {
                    issues.dropped = true;
                } else {
                    #[cfg(not(unix))]
                    let name = name.to_ascii_uppercase();
                    self.0.insert(name, value);
                }
            }
        }
        issues
    }

    pub fn apply(
        &self,
        cmd: &mut tokio::process::Command,
        policy: Option<&crate::util::ShellEnvironmentPolicy>,
    ) {
        for (name, value) in &self.0 {
            let Ok(key) = std::str::from_utf8(name) else {
                continue;
            };
            if is_denied_env_name(name) || policy.is_some_and(|p| !p.allows(key)) {
                continue;
            }
            if let Some(value) = value.as_deref().and_then(os_string) {
                cmd.env(key, value);
            } else {
                cmd.env_remove(key);
            }
        }
    }
}

fn os_string(bytes: &[u8]) -> Option<OsString> {
    if bytes.contains(&0) {
        return None;
    }
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStrExt;
        Some(std::ffi::OsStr::from_bytes(bytes).to_owned())
    }
    #[cfg(not(unix))]
    {
        std::str::from_utf8(bytes).ok().map(OsString::from)
    }
}

/// True for a variable name the dump never carries into a snapshot (the dump's own `grep -v` list plus the credential
/// denylist). Compared case-insensitively, as the dump's filter is.
pub(super) fn is_denied_env_name(name: &[u8]) -> bool {
    let name = String::from_utf8_lossy(name).to_ascii_uppercase();
    const DENIED: &[&str] = &[
        "SUDO_ASKPASS",
        "FUIGO_ASKPASS",
        "ELECTRON_RUN_AS_NODE",
        "SSH_AUTH_SOCK",
        "DBUS_SESSION_BUS_ADDRESS",
        "XDG_RUNTIME_DIR",
        "WAYLAND_DISPLAY",
        "GPG_TTY",
        "FUIGO_AGENT",
    ];
    name.ends_with("_PROXY")
        || name.contains("FUIGO_SANDBOX")
        || DENIED.contains(&name.as_str())
        || crate::util::shell_env_policy::credential_env_names()
            .iter()
            .any(|denied| denied.eq_ignore_ascii_case(&name))
}

pub(super) fn export_words(args: &[Vec<u8>]) -> Option<Vec<EnvEntry>> {
    let mut entries = Vec::new();
    for arg in args {
        if let Some(flags) = arg.strip_prefix(b"-") {
            let attributes = !flags.is_empty()
                && flags
                    .iter()
                    .all(|b| matches!(b, b'x' | b'r' | b'i' | b'l' | b'u' | b't' | b'g'));
            if !attributes {
                return None;
            }
            continue;
        }
        let (name, value) = match arg.iter().position(|&b| b == b'=') {
            Some(eq) => (&arg[..eq], Some(arg[eq + 1..].to_vec())),
            None => (arg.as_slice(), None),
        };
        if !is_env_name(name) {
            return None;
        }
        entries.push((name.to_vec(), value));
    }
    Some(entries)
}

/// `[A-Za-z_][A-Za-z0-9_]*`.
pub(super) fn is_env_name(name: &[u8]) -> bool {
    name.split_first().is_some_and(|(first, rest)| {
        (first.is_ascii_alphabetic() || *first == b'_')
            && rest.iter().all(|b| b.is_ascii_alphanumeric() || *b == b'_')
    })
}

/// `script` as shell commands (split at unquoted newlines and `;`), each a list of words with
/// their quoting removed: `'…'`, `"…"`, `$'…'` and a backslash outside quotes. `None` for a
/// command that needs more than quote removal (an expansion, a subshell, a redirection); an
/// unterminated quote ends the read.
pub(super) fn shell_commands(script: &[u8]) -> Vec<Option<Vec<Vec<u8>>>> {
    let mut rest = script;
    let mut commands = Vec::new();
    let mut words = Some(Vec::new());
    let mut word: Option<Vec<u8>> = None;
    while let Some((&byte, tail)) = rest.split_first() {
        rest = tail;
        match byte {
            b' ' | b'\t' | b'\r' => end_word(&mut word, &mut words),
            b'\n' | b';' => {
                end_word(&mut word, &mut words);
                if words.as_ref().is_none_or(|words| !words.is_empty()) {
                    commands.push(words.replace(Vec::new()));
                }
            }
            b'\\' => {
                if let Some((&escaped, tail)) = rest.split_first() {
                    rest = tail;
                    if escaped != b'\n' {
                        word.get_or_insert_with(Vec::new).push(escaped);
                    }
                }
            }
            b'#' if word.is_none() => {
                rest = rest
                    .iter()
                    .position(|&b| b == b'\n')
                    .map_or(&[], |end| &rest[end..]);
            }
            b'\'' => {
                let Some(end) = rest.iter().position(|&b| b == b'\'') else {
                    commands.push(None);
                    return commands;
                };
                let (quoted, tail) = rest.split_at(end);
                word.get_or_insert_with(Vec::new).extend_from_slice(quoted);
                rest = tail.get(1..).unwrap_or_default();
            }
            b'"' | b'$' if byte == b'"' || rest.first() == Some(&b'\'') => {
                let quoted = word.get_or_insert_with(Vec::new);
                let read = if byte == b'"' {
                    double_quoted(rest, quoted)
                } else {
                    ansi_c_quoted(rest.get(1..).unwrap_or_default(), quoted)
                };
                let Some((tail, readable)) = read else {
                    commands.push(None);
                    return commands;
                };
                rest = tail;
                if !readable {
                    words = None;
                }
            }
            b'$' | b'`' | b'(' | b')' | b'|' | b'&' | b'<' | b'>' => words = None,
            other => word.get_or_insert_with(Vec::new).push(other),
        }
    }
    end_word(&mut word, &mut words);
    if words.as_ref().is_none_or(|words| !words.is_empty()) {
        commands.push(words);
    }
    commands
}

fn end_word(word: &mut Option<Vec<u8>>, words: &mut Option<Vec<Vec<u8>>>) {
    if let (Some(word), Some(words)) = (word.take(), words.as_mut()) {
        words.push(word);
    }
}

/// The rest of a `"…"` word into `word`: what follows the closing quote (`None` when there is
/// none) and whether the word is its text alone. A backslash escapes only `$`, `` ` ``, `"`, `\`
/// and a newline, as in the shell; an unescaped `$` or `` ` `` is an expansion, not text.
fn double_quoted<'a>(mut rest: &'a [u8], word: &mut Vec<u8>) -> Option<(&'a [u8], bool)> {
    let mut readable = true;
    loop {
        let (&byte, tail) = rest.split_first()?;
        rest = tail;
        match byte {
            b'"' => return Some((rest, readable)),
            b'\\' => {
                let (&escaped, tail) = rest.split_first()?;
                rest = tail;
                match escaped {
                    b'$' | b'`' | b'"' | b'\\' => word.push(escaped),
                    b'\n' => {}
                    other => word.extend_from_slice(&[b'\\', other]),
                }
            }
            b'$' | b'`' => readable = false,
            other => word.push(other),
        }
    }
}

/// The rest of a `$'…'` word into `word` with its escapes decoded: what follows the closing quote
/// (`None` when there is none) and whether every escape was one this decodes. `\u`, `\c` and the
/// like are not, and leave the command unread rather than wrong.
fn ansi_c_quoted<'a>(mut rest: &'a [u8], word: &mut Vec<u8>) -> Option<(&'a [u8], bool)> {
    let mut readable = true;
    loop {
        let (&byte, tail) = rest.split_first()?;
        rest = tail;
        if byte == b'\'' {
            return Some((rest, readable));
        }
        if byte != b'\\' {
            word.push(byte);
            continue;
        }
        let (&escaped, tail) = rest.split_first()?;
        rest = tail;
        let decoded = match escaped {
            b'n' => Some(b'\n'),
            b't' => Some(b'\t'),
            b'r' => Some(b'\r'),
            b'a' => Some(0x07),
            b'b' => Some(0x08),
            b'e' | b'E' => Some(0x1b),
            b'f' => Some(0x0c),
            b'v' => Some(0x0b),
            b'\\' | b'\'' | b'"' | b'?' => Some(escaped),
            b'0'..=b'7' | b'x' => {
                let (radix, lead) = if escaped == b'x' {
                    (16, String::new())
                } else {
                    (8, char::from(escaped).to_string())
                };
                let digits = rest
                    .iter()
                    .take_while(|b| char::from(**b).is_digit(radix))
                    .take(2)
                    .count();
                let (more, tail) = rest.split_at(digits);
                rest = tail;
                let text: String = lead
                    .chars()
                    .chain(more.iter().map(|b| char::from(*b)))
                    .collect();
                u32::from_str_radix(&text, radix)
                    .ok()
                    .and_then(|value| u8::try_from(value).ok())
            }
            _ => None,
        };
        match decoded {
            Some(decoded) => word.push(decoded),
            None => readable = false,
        }
    }
}
