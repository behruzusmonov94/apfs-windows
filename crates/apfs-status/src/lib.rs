//! What the Windows service tells the tray icon. The service has all rights and
//! the icon has none, so it is a text file that only the service can write.

use std::{env, path::PathBuf};

/// Name of the Windows service.
pub const SERVICE: &str = "ApfsAuto";
/// The file in [`folder`] that holds the text made by [`to_text`].
pub const FILE: &str = "state.txt";

/// Where everything is installed. Only administrators may write there.
pub fn folder() -> Option<PathBuf> {
    Some(PathBuf::from(env::var_os("ProgramFiles")?).join("APFS for Windows"))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Access {
    Write,
    Read,
    /// It has no drive.
    None,
}

/// Why a volume cannot be opened, or not for writing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Problem {
    /// It shares its disk with other volumes.
    Several,
    /// Writing failed, so it stays read-only until the disk is plugged in again.
    Failed,
    /// It uses features that cannot be changed yet, such as snapshots.
    Unsupported,
    Encrypted,
    /// It could not be opened at all.
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Volume {
    /// The volume's UUID as 32 hexadecimal digits.
    pub id: String,
    pub name: String,
    /// The disk, such as `\\.\PhysicalDrive1`.
    pub disk: String,
    /// Such as `E:`; empty without [`Access`].
    pub drive: String,
    pub access: Access,
    pub problem: Option<Problem>,
}

const ACCESS: [(Access, &str); 3] = [(Access::Write, "write"), (Access::Read, "read"), (Access::None, "none")];
const PROBLEMS: [(Problem, &str); 5] = [
    (Problem::Several, "several"),
    (Problem::Failed, "failed"),
    (Problem::Unsupported, "unsupported"),
    (Problem::Encrypted, "encrypted"),
    (Problem::Error, "error"),
];

fn word<T: PartialEq>(table: &[(T, &'static str)], value: &T) -> &'static str {
    table.iter().find(|(v, _)| v == value).map_or("", |(_, w)| w)
}

fn value<T: Copy>(table: &[(T, &str)], word: &str) -> Option<T> {
    table.iter().find(|(_, w)| *w == word).map(|(v, _)| *v)
}

/// One line for each volume, with the name last since it can be anything.
pub fn to_text(volumes: &[Volume]) -> String {
    let line = |v: &Volume| {
        let problem = v.problem.map_or("", |p| word(&PROBLEMS, &p));
        let name: String = v.name.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
        format!("{}\t{}\t{}\t{}\t{problem}\t{name}\n", v.id, v.disk, v.drive, word(&ACCESS, &v.access))
    };
    volumes.iter().map(line).collect()
}

/// Lines that make no sense are left out.
pub fn parse(text: &str) -> Vec<Volume> {
    let line = |l: &str| {
        let mut parts = l.splitn(6, '\t').map(str::to_owned);
        let (id, disk, drive) = (parts.next()?, parts.next()?, parts.next()?);
        let access = value(&ACCESS, &parts.next()?)?;
        let problem = value(&PROBLEMS, &parts.next()?);
        Some(Volume { id, name: parts.next()?, disk, drive, access, problem })
    };
    text.lines().filter_map(line).collect()
}

#[test]
fn round_trip() {
    let volume = |name: &str, access, problem| Volume {
        id: "00FF".into(),
        name: name.into(),
        disk: r"\\.\PhysicalDrive1".into(),
        drive: if access == Access::None { String::new() } else { "E:".into() },
        access,
        problem,
    };
    let mut volumes = vec![
        volume("Mening SSD’im", Access::Write, None),
        volume("a b", Access::Read, Some(Problem::Several)),
        volume("", Access::None, Some(Problem::Encrypted)),
    ];
    assert_eq!(parse(&to_text(&volumes)), volumes);
    // A name must not be able to add lines or fields.
    volumes = vec![volume("x\ny\tz", Access::Read, None)];
    assert_eq!(parse(&to_text(&volumes))[0].name, "x y z");
    assert_eq!(parse("garbage\n\t\t\n"), []);
}
