//! What a unit's files say that `systemctl show` does not: its `Condition...=` and `Assert...=`
//! lines (`show` prints them as `[unprintable]`) and what its `[Install]` section hooks it to.
//! The file system conditions are judged here; every other kind is outside the model.

use std::io::ErrorKind;
use std::path::Path;

use spectra_base::fs::{FileInfo, FileType, Fs};

use super::{Evidence, Unsupported};

/// One `Key=value` line of a unit file.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Setting {
    pub section: String,
    pub key: String,
    pub value: String,
    pub file: String,
    pub line: i64,
}

impl Setting {
    pub fn text(&self) -> String {
        format!("{}={}", self.key, self.value)
    }

    pub fn evidence(&self) -> Evidence {
        Evidence { source: self.file.clone(), line: self.line, text: self.text() }
    }
}

/// The settings of one unit file: comments dropped, lines ending in `\` joined to the next.
pub fn parse(text: &str, file: &str) -> Vec<Setting> {
    let mut out = Vec::new();
    let mut section = String::new();
    // The logical line being joined, and the line it began on.
    let mut joined: Option<(String, usize)> = None;
    for (i, raw) in text.lines().enumerate() {
        let line = raw.trim();
        // systemd drops comments between continued lines too.
        if line.starts_with(['#', ';']) || (line.is_empty() && joined.is_none()) {
            continue;
        }
        let (mut whole, start) = joined.take().unwrap_or((String::new(), i + 1));
        if let Some(head) = line.strip_suffix('\\') {
            whole.push_str(head);
            whole.push(' ');
            joined = Some((whole, start));
            continue;
        }
        whole.push_str(line);
        if let Some(name) = whole.strip_prefix('[').and_then(|w| w.strip_suffix(']')) {
            section = name.to_string();
        } else if let Some((key, value)) = whole.split_once('=') {
            out.push(Setting {
                section: section.clone(),
                key: key.trim().to_string(),
                value: value.trim().to_string(),
                file: file.to_string(),
                line: i64::try_from(start).unwrap_or(0),
            });
        }
    }
    out
}

/// The settings of a unit's files in the order systemd applies them.
pub fn read(fs: &dyn Fs, files: &[String]) -> Result<Vec<Setting>, Unsupported> {
    let mut out = Vec::new();
    for file in files {
        let text = fs.read(Path::new(file)).map_err(|e| Unsupported {
            construct: "unit file".into(),
            source: file.clone(),
            line: 0,
            reason: format!("cannot be read: {e}"),
        })?;
        out.extend(parse(&String::from_utf8_lossy(&text), file));
    }
    Ok(out)
}

/// Whether a unit's conditions let it start on this host.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Holds,
    /// Always false here. `assert` tells a failed job from a silently skipped one.
    Fails {
        assert: bool,
        settings: Vec<Setting>,
    },
    Unknown(Vec<Unsupported>),
}

/// Judges the `Assert...=` and then the `Condition...=` lines among `settings`.
pub fn judge(fs: &dyn Fs, settings: &[Setting]) -> Verdict {
    let mut unknown = Vec::new();
    for prefix in ["Assert", "Condition"] {
        match judge_list(fs, &effective(settings, prefix), prefix) {
            Verdict::Holds => {}
            Verdict::Unknown(u) => unknown.extend(u),
            fails @ Verdict::Fails { .. } => return fails,
        }
    }
    if unknown.is_empty() { Verdict::Holds } else { Verdict::Unknown(unknown) }
}

/// The list as systemd ends up with it: an empty assignment of any kind clears what came before.
fn effective<'s>(settings: &'s [Setting], prefix: &str) -> Vec<&'s Setting> {
    let mut list = Vec::new();
    for s in settings.iter().filter(|s| s.section == "Unit" && s.key.starts_with(prefix)) {
        if s.value.is_empty() {
            list.clear();
        } else {
            list.push(s);
        }
    }
    list
}

/// Every plain condition must hold, and one of those marked `|` when there are any.
fn judge_list(fs: &dyn Fs, list: &[&Setting], prefix: &str) -> Verdict {
    let assert = prefix == "Assert";
    let mut unknown = Vec::new();
    let mut alternatives = Vec::new();
    for s in list {
        let (triggering, value) = match s.value.strip_prefix('|') {
            Some(rest) => (true, rest.trim_start()),
            None => (false, s.value.as_str()),
        };
        let holds = holds(fs, &s.key[prefix.len()..], value);
        if triggering {
            alternatives.push((*s, holds));
            continue;
        }
        match holds {
            Ok(true) => {}
            Ok(false) => return Verdict::Fails { assert, settings: vec![(*s).clone()] },
            Err(reason) => unknown.push(outside(s, reason)),
        }
    }
    if !alternatives.is_empty() && !alternatives.iter().any(|(_, h)| *h == Ok(true)) {
        if alternatives.iter().all(|(_, h)| *h == Ok(false)) {
            return Verdict::Fails { assert, settings: alternatives.into_iter().map(|(s, _)| s.clone()).collect() };
        }
        unknown.extend(alternatives.into_iter().filter_map(|(s, h)| Some(outside(s, h.err()?))));
    }
    if unknown.is_empty() { Verdict::Holds } else { Verdict::Unknown(unknown) }
}

fn outside(s: &Setting, reason: String) -> Unsupported {
    Unsupported { construct: s.text(), source: s.file.clone(), line: s.line, reason }
}

/// One condition's truth on this host, or why it is not judged.
fn holds(fs: &dyn Fs, kind: &str, value: &str) -> Result<bool, String> {
    let test: fn(&FileInfo) -> bool = match kind {
        "PathExists" => |_| true,
        "PathIsDirectory" => |i| i.file_type == FileType::Dir,
        "PathIsSymbolicLink" => |i| i.file_type == FileType::Symlink,
        "FileNotEmpty" => |i| i.file_type == FileType::File && i.len > 0,
        "FileIsExecutable" => |i| i.file_type == FileType::File && i.mode & 0o111 != 0,
        _ => return Err("this kind of condition is not modelled".into()),
    };
    let (negated, path) = match value.strip_prefix('!') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, value),
    };
    if path.contains('%') {
        return Err("specifiers are not expanded".into());
    }
    if !path.starts_with('/') {
        return Err("not an absolute path".into());
    }
    let path = Path::new(path);
    let info = if kind == "PathIsSymbolicLink" { fs.symlink_metadata(path) } else { fs.metadata(path) };
    let found = match info {
        Ok(info) => test(&info),
        Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) => false,
        Err(e) => return Err(format!("the path cannot be checked: {e}")),
    };
    Ok(found != negated)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testfs::MemFs;

    fn verdict(unit: &str) -> Verdict {
        let fs = MemFs::new();
        fs.dir("/etc/app")
            .file("/etc/app/conf", "x")
            .file("/etc/app/empty", "")
            .file_mode("/bin/tool", "x", 0o755)
            .link("/lnk", "/bin/tool");
        judge(&fs, &parse(&format!("[Unit]\n{unit}"), "/u"))
    }

    fn failing(unit: &str) -> Vec<String> {
        match verdict(unit) {
            Verdict::Fails { settings, .. } => settings.iter().map(Setting::text).collect(),
            other => panic!("{unit}: {other:?}"),
        }
    }

    #[test]
    fn file_system_conditions_are_judged() {
        for holds in [
            "ConditionPathExists=/etc/app/conf",
            "ConditionPathExists=!/etc/none",
            "ConditionPathExists= ! /etc/none",
            "ConditionPathIsDirectory=/etc/app",
            "ConditionPathIsSymbolicLink=/lnk",
            "ConditionPathIsSymbolicLink=!/bin/tool",
            "ConditionFileNotEmpty=/etc/app/conf",
            "ConditionFileIsExecutable=/lnk",
            "Description=no conditions",
        ] {
            assert_eq!(verdict(holds), Verdict::Holds, "{holds}");
        }
        for fails in [
            "ConditionPathExists=/etc/none",
            "ConditionPathExists=!/etc/app/conf",
            "AssertPathIsDirectory=/etc/app/conf",
            "ConditionFileNotEmpty=/etc/app/empty",
            "ConditionFileIsExecutable=/etc/app/conf",
        ] {
            assert_eq!(failing(fails), [fails]);
        }
    }

    #[test]
    fn a_false_condition_decides_even_beside_an_unknown_one() {
        assert_eq!(failing("ConditionVirtualization=vm\nConditionPathExists=/none"), ["ConditionPathExists=/none"]);
        assert!(matches!(verdict("AssertPathExists=/none"), Verdict::Fails { assert: true, .. }));
    }

    #[test]
    fn one_alternative_is_enough() {
        assert_eq!(verdict("ConditionPathExists=|/none\nConditionPathExists=|/bin/tool"), Verdict::Holds);
        assert_eq!(verdict("ConditionVirtualization=|vm\nConditionPathExists=|/bin/tool"), Verdict::Holds);
        assert_eq!(failing("ConditionPathExists=|/none\nConditionPathExists=|!/bin/tool").len(), 2);
        assert!(matches!(verdict("ConditionVirtualization=|vm\nConditionPathExists=|/none"), Verdict::Unknown(u) if u.len() == 1));
    }

    #[test]
    fn what_is_not_modelled_is_unknown() {
        for unit in ["ConditionVirtualization=vm", "ConditionPathExists=/run/%i", "ConditionPathExists=relative", "AssertKernelVersion=>6"]
        {
            assert!(matches!(verdict(unit), Verdict::Unknown(u) if u[0].construct == unit && u[0].line == 2), "{unit}");
        }
    }

    #[test]
    fn an_empty_assignment_clears_its_own_list() {
        assert_eq!(verdict("ConditionPathExists=/none\nConditionVirtualization="), Verdict::Holds);
        assert_eq!(failing("AssertPathExists=/none\nConditionPathExists="), ["AssertPathExists=/none"]);
    }

    #[test]
    fn lines_are_joined_and_sections_kept_apart() {
        let got = parse("# c\n[Unit]\nAfter=a \\\n# between\n  b\n\n[Install]\nWantedBy = x.target\n", "/f");
        let rows: Vec<_> = got.iter().map(|s| (s.section.as_str(), s.key.as_str(), s.value.as_str(), s.line)).collect();
        assert_eq!(rows, [("Unit", "After", "a  b", 3), ("Install", "WantedBy", "x.target", 8)]);
    }
}
