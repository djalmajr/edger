//! What the arguments of `edger` ask for (EDG-206).
//!
//! Only `edger` alone, and the arguments that the guardian gives to the
//! instances it starts, start a server. Anything that is not known is refused:
//! a second EdgeR in the container of a running one, started by a word that it
//! ignored, would share its volume and its memory.

use std::ffi::OsString;

use crate::instance::InstanceLink;

const HELP: &str = "\
Usage: edger              start the server; its settings are environment variables
       edger admin ...    talk to the server that runs here (see `edger admin --help`)

Options:
  -h, --help       show this text
  -V, --version    show the version
";

/// What `edger` has to do. The arguments do not have the name of the program.
#[derive(Debug, PartialEq, Eq)]
pub enum Asked {
    /// Start: a server, a guardian or one of its instances.
    Serve,
    /// `edger admin`, with the arguments after that word.
    Admin,
    /// Write this on the standard output and end well.
    Text(String),
    /// Write this on the standard error and end with 2.
    Refused(String),
}

/// Reads only the arguments: no file, no environment, no descriptor.
pub fn asked(args: &[OsString]) -> Asked {
    let Some(first) = args.first() else {
        return Asked::Serve;
    };
    if first == "admin" {
        return Asked::Admin;
    }
    if InstanceLink::is_asked_by(args) {
        return Asked::Serve;
    }
    if args.len() == 1 {
        if first == "--version" || first == "-V" {
            return Asked::Text(format!("edger {}\n", env!("CARGO_PKG_VERSION")));
        }
        if first == "--help" || first == "-h" {
            return Asked::Text(HELP.to_string());
        }
    }
    let unknown: Vec<_> = args.iter().map(|arg| format!("{arg:?}")).collect();
    Asked::Refused(format!(
        "edger: arguments not understood: {}\nThe server was not started. Try `edger --help`.\n",
        unknown.join(" ")
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ask(args: &[&str]) -> Asked {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        asked(&args)
    }

    #[test]
    fn only_no_argument_and_the_ones_of_the_guardian_start_a_server() {
        assert_eq!(ask(&[]), Asked::Serve);
        assert_eq!(ask(&["--instance", "1", "active"]), Asked::Serve);
        assert_eq!(ask(&["--instance", "2", "spare"]), Asked::Serve);
    }

    #[test]
    fn admin_goes_on_with_whatever_comes_after_it() {
        assert_eq!(ask(&["admin"]), Asked::Admin);
        assert_eq!(ask(&["admin", "--version"]), Asked::Admin);
    }

    #[test]
    fn the_version_and_the_help_are_only_text() {
        let version = Asked::Text(format!("edger {}\n", env!("CARGO_PKG_VERSION")));
        assert_eq!(ask(&["--version"]), version);
        assert_eq!(ask(&["-V"]), version);
        assert_eq!(ask(&["--help"]), Asked::Text(HELP.to_string()));
        assert_eq!(ask(&["-h"]), Asked::Text(HELP.to_string()));
    }

    #[test]
    fn anything_else_is_refused_and_named() {
        for args in [
            &["amdin", "workers"][..],
            &["serve"],
            &[""],
            &["--version", "x"],
            &["--instance"],
            &["--instance", "1"],
            &["--instance", "one", "active"],
            &["--instance", "1", "leader"],
            &["--instance", "1", "active", "x"],
        ] {
            let Asked::Refused(text) = ask(args) else {
                panic!("{args:?} was accepted");
            };
            for arg in args {
                assert!(text.contains(&format!("{arg:?}")), "{text}");
            }
        }
    }
}
