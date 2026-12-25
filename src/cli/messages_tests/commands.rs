//! The `goetia ...` commands that messages tell a person to run, checked against the program's own parser.

use std::collections::BTreeSet;
use std::path::Path;

use clap::Parser as _;

use crate::cli::Cli;

/// Each command that starts a string or a quotation in the text of `source`, with `x` for what is filled in. Comments
/// are not text of the program, and a command whose verb is filled in cannot be read here.
fn commands_named_in(source: &str) -> Vec<String> {
    let text: String = source
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        // A string goes on in the next line after a backslash.
        .map(|line| {
            line.strip_suffix('\\')
                .map_or_else(|| format!("{line}\n"), str::to_owned)
        })
        .collect();
    let named = text.match_indices("goetia daemon ").filter_map(|(at, _)| {
        text[..at].ends_with(['`', '"']).then_some(())?;
        text[at..].split(['`', '"']).next()
    });
    let named = named.filter(|command| !command.starts_with("goetia daemon {"));
    named
        .map(|command| {
            let mut filled = String::new();
            for part in command.split('{') {
                filled.push_str(part.split_once('}').map_or(part, |(_, rest)| rest));
                filled.push('x');
            }
            filled.pop();
            filled
        })
        .collect()
}

fn read(dir: &Path, named: &mut BTreeSet<String>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        let name = path.file_name().unwrap().to_str().unwrap();
        if path.is_dir() {
            if !name.ends_with("_tests") {
                read(&path, named);
            }
        } else if name.ends_with(".rs") && !name.ends_with("_tests.rs") {
            named.extend(commands_named_in(&std::fs::read_to_string(&path).unwrap()));
        }
    }
}

/// The source is read for them, since each platform builds the messages of its own backend alone.
#[skuld::test]
fn every_command_a_message_names_is_one_the_program_takes() {
    let mut named = BTreeSet::new();
    read(&Path::new(env!("CARGO_MANIFEST_DIR")).join("src"), &mut named);

    for known in [
        "goetia daemon install --force",
        "goetia daemon kill x",
        "goetia daemon uninstall --no-stop x",
    ] {
        assert!(named.contains(known), "`{known}` was not found in {named:?}");
    }
    let refused: Vec<String> = named
        .iter()
        .filter_map(|command| {
            Some(format!(
                "`{command}`: {}",
                Cli::try_parse_from(command.split(' ')).err()?
            ))
        })
        .collect();
    assert!(refused.is_empty(), "{}", refused.join("\n"));
}
