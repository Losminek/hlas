//! Launch at login through `~/.config/autostart/` (block 2C), the XDG
//! Autostart way that GNOME, KDE and the other desktops follow.

use anyhow::{Context, Result};
use std::path::{Path, PathBuf};

const FILE_NAME: &str = "hlas.desktop";

fn entry_path() -> Result<PathBuf> {
    // `dirs` honours $XDG_CONFIG_HOME.
    Ok(dirs::config_dir()
        .context("no config directory")?
        .join("autostart")
        .join(FILE_NAME))
}

pub fn is_enabled() -> bool {
    entry_path()
        .and_then(|p| Ok(std::fs::read_to_string(p)?))
        .map(|text| entry_enabled(&text))
        .unwrap_or(false)
}

pub fn set(enabled: bool) -> Result<()> {
    let path = entry_path()?;
    if !enabled {
        return match std::fs::remove_file(&path) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("removing {}", path.display()))
            }
            _ => Ok(()),
        };
    }
    let exe = std::env::current_exe().context("own executable path")?;
    let text = entry(&exe)?;
    let dir = path.parent().context("autostart directory")?;
    std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
    // Write and rename, so a crash never leaves a half-written entry.
    let tmp = dir.join(format!(".{FILE_NAME}.tmp"));
    std::fs::write(&tmp, text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path).with_context(|| format!("writing {}", path.display()))?;
    Ok(())
}

fn entry(exe: &Path) -> Result<String> {
    let exe = exe
        .to_str()
        .context("the executable path is not valid UTF-8")?;
    Ok(format!(
        "[Desktop Entry]\n\
         Type=Application\n\
         Name=Hlas\n\
         Comment=Dictation from a keyboard shortcut\n\
         Exec={}\n\
         Icon=hlas\n\
         Terminal=false\n\
         X-GNOME-Autostart-enabled=true\n",
        exec_value(&[exe])
    ))
}

/// Builds an `Exec=` value per the Desktop Entry Specification: an argument
/// with reserved characters is double-quoted, and inside the quotes `"`, `` ` ``,
/// `$` and `\` get a backslash. Then the string-value escapes apply on top
/// (`\` becomes `\\`, so a literal backslash ends up as four), and `%` is
/// doubled so it is never read as a field code.
fn exec_value(args: &[&str]) -> String {
    args.iter()
        .map(|a| escape_value(&quote_arg(a)).replace('%', "%%"))
        .collect::<Vec<_>>()
        .join(" ")
}

fn quote_arg(arg: &str) -> String {
    const RESERVED: &[char] = &[
        ' ', '\t', '\n', '"', '\'', '\\', '>', '<', '~', '|', '&', ';', '$', '*', '?', '#', '(',
        ')', '`',
    ];
    if !arg.is_empty() && !arg.contains(RESERVED) {
        return arg.to_string();
    }
    let mut out = String::with_capacity(arg.len() + 2);
    out.push('"');
    for c in arg.chars() {
        if matches!(c, '"' | '`' | '$' | '\\') {
            out.push('\\');
        }
        out.push(c);
    }
    out.push('"');
    out
}

/// The general escapes for values of type string.
fn escape_value(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\t' => out.push_str("\\t"),
            '\r' => out.push_str("\\r"),
            _ => out.push(c),
        }
    }
    out
}

/// An entry counts as on unless it hides itself or switches GNOME autostart off.
fn entry_enabled(text: &str) -> bool {
    let mut in_entry = false;
    let mut seen_entry = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            in_entry = line == "[Desktop Entry]";
            seen_entry |= in_entry;
            continue;
        }
        if !in_entry {
            continue;
        }
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        match (key.trim(), value.trim()) {
            ("Hidden", "true") | ("X-GNOME-Autostart-enabled", "false") => return false,
            _ => {}
        }
    }
    seen_entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plain_path_is_not_quoted() {
        assert_eq!(exec_value(&["/usr/bin/hlas"]), "/usr/bin/hlas");
    }

    #[test]
    fn spaces_are_quoted() {
        assert_eq!(
            exec_value(&["/home/u/My Apps/hlas"]),
            r#""/home/u/My Apps/hlas""#
        );
    }

    #[test]
    fn quoting_escapes_then_string_escapes() {
        // " $ ` get one backslash inside the quotes; that backslash is then
        // doubled by the string escapes.
        assert_eq!(exec_value(&[r#"/a"b"#]), r#""/a\\"b""#);
        assert_eq!(exec_value(&["/a$b"]), r#""/a\\$b""#);
        assert_eq!(exec_value(&["/a`b"]), r#""/a\\`b""#);
        // A literal backslash needs four.
        assert_eq!(exec_value(&[r"/a\b"]), r#""/a\\\\b""#);
    }

    #[test]
    fn percent_is_doubled() {
        assert_eq!(exec_value(&["/opt/100%/hlas"]), "/opt/100%%/hlas");
        assert_eq!(exec_value(&["/opt/a b%/hlas"]), r#""/opt/a b%%/hlas""#);
    }

    #[test]
    fn other_reserved_characters_are_quoted() {
        for c in ['\'', '>', '<', '~', '|', '&', ';', '*', '?', '#', '(', ')'] {
            let arg = format!("/x{c}y");
            assert_eq!(exec_value(&[&arg]), format!("\"{arg}\""), "{c}");
        }
        assert_eq!(exec_value(&["/a\tb"]), r#""/a\tb""#);
        assert_eq!(exec_value(&["/a", "b c"]), r#"/a "b c""#);
    }

    #[test]
    fn written_entry_is_enabled() {
        let text = entry(Path::new("/home/u/.local/bin/hlas")).unwrap();
        assert!(text.contains("\nExec=/home/u/.local/bin/hlas\n"));
        assert!(text.contains("\nX-GNOME-Autostart-enabled=true\n"));
        assert!(entry_enabled(&text));
    }

    #[test]
    fn hidden_or_switched_off_entries_are_off() {
        assert!(!entry_enabled("[Desktop Entry]\nExec=hlas\nHidden=true\n"));
        assert!(!entry_enabled(
            "[Desktop Entry]\nExec=hlas\nX-GNOME-Autostart-enabled=false\n"
        ));
        assert!(!entry_enabled(""));
        assert!(entry_enabled(
            "[Desktop Entry]\nExec=hlas\n[Desktop Action x]\nHidden=true\n"
        ));
    }
}
