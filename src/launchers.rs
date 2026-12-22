//! Prefix commands that run another command unchanged, such as `env` and
//! `timeout`. Classification looks through them. The argument vector that is
//! executed never changes.

use std::ffi::OsString;
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

const MAX_PREFIXES: usize = 4;

/// The innermost command of `argv`, or `argv` itself without a known prefix.
pub(crate) fn inner(argv: &[OsString]) -> &[OsString] {
    let mut command = argv;
    for _ in 0..MAX_PREFIXES {
        match strip(command) {
            Some(next) if !next.is_empty() => command = next,
            _ => break,
        }
    }
    command
}

fn strip(argv: &[OsString]) -> Option<&[OsString]> {
    let (tool, args) = argv.split_first()?;
    match Path::new(tool).file_name()?.to_str()? {
        "env" => env(args),
        "timeout" | "gtimeout" => {
            let rest = options(args, &["-k", "--kill-after", "-s", "--signal"])?;
            rest.get(1..)
        }
        "nice" => options(args, &["-n", "--adjustment"]),
        "ionice" => options(args, &["-c", "--class", "-n", "--classdata"]),
        "nohup" | "time" | "command" | "exec" => options(args, &[]),
        "caffeinate" => options(args, &["-t", "-w"]),
        "mise" | "rtx" => {
            let (word, rest) = args.split_first()?;
            if word != "exec" && word != "x" {
                return None;
            }
            // Tool versions come first, so only an explicit separator is safe.
            let separator = rest.iter().position(|arg| arg == "--")?;
            rest.get(separator + 1..)
        }
        "corepack" => {
            let name = args.first()?.as_bytes();
            [&b"pnpm"[..], b"npm", b"yarn", b"npx"]
                .contains(&name)
                .then_some(args)
        }
        _ => None,
    }
}

/// Skip leading options. `None` when an option ends the command itself.
fn options<'a>(args: &'a [OsString], with_value: &[&str]) -> Option<&'a [OsString]> {
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        let bytes = arg.as_bytes();
        if bytes == b"--" {
            return args.get(index + 1..);
        }
        if bytes == b"--help" || bytes == b"--version" {
            return None;
        }
        if bytes.len() < 2 || bytes[0] != b'-' {
            break;
        }
        index += if with_value.iter().any(|name| arg == name) {
            2
        } else {
            1
        };
    }
    args.get(index..)
}

fn env(args: &[OsString]) -> Option<&[OsString]> {
    let rest = options(args, &["-u", "--unset", "-C", "--chdir"])?;
    // -S holds a whole command line in one argument.
    if args[..args.len() - rest.len()].iter().any(|arg| {
        arg.as_bytes().starts_with(b"-S") || arg.as_bytes().starts_with(b"--split-string")
    }) {
        return None;
    }
    let command = rest
        .iter()
        .position(|arg| !arg.as_bytes().contains(&b'='))?;
    rest.get(command..)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(items: &[&str], expected: &[&str]) {
        let argv: Vec<OsString> = items.iter().map(OsString::from).collect();
        assert_eq!(inner(&argv), expected, "{items:?}");
    }

    #[test]
    fn looks_through_known_prefixes_only() {
        check(&["pnpm", "build"], &["pnpm", "build"]);
        check(&["env", "A=1", "B=2", "tsc", "-b"], &["tsc", "-b"]);
        check(&["/usr/bin/env", "-u", "CI", "tsc"], &["tsc"]);
        check(
            &[
                "timeout", "-k", "5", "600", "nice", "-n", "10", "npx", "tsc",
            ],
            &["npx", "tsc"],
        );
        check(&["timeout", "--signal=TERM", "60", "tsc"], &["tsc"]);
        check(
            &["mise", "exec", "node@24", "--", "pnpm", "build"],
            &["pnpm", "build"],
        );
        check(&["corepack", "pnpm", "build"], &["pnpm", "build"]);
        for unchanged in [
            &["env"][..],
            &["env", "A=1"],
            &["env", "-S", "tsc -b"],
            &["timeout", "60"],
            &["timeout", "--help"],
            &["mise", "exec", "pnpm", "build"],
            &["mise", "run", "build"],
            &["sh", "-c", "tsc"],
            &["corepack", "enable"],
        ] {
            check(unchanged, unchanged);
        }
    }
}
