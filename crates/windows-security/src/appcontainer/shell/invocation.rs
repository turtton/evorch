//! Interpret only an unambiguous direct invocation. A shell command is
//! never built from a program's output or from the parsed arguments.
use super::{super::process::Program, Image};
use std::{ffi::OsString, io};

/// An immutable Windows command. Native utility names are resolved from
/// the system directory by the blocking launch owner.
#[derive(Debug)]
pub struct Invocation(Kind);

#[derive(Debug)]
enum Kind {
    Script(OsString),
    Utility {
        image: &'static str,
        args: Vec<OsString>,
    },
}

fn invalid() -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        "expected one command with simple literal arguments, quote whole arguments containing spaces",
    )
}

impl Invocation {
    pub fn parse(script: String) -> io::Result<Self> {
        let text = script.trim_start_matches([' ', '\t']);
        if text.is_empty()
            || text.contains(['\0', '\r', '\n'])
            || script.encode_utf16().count() > 8191
        {
            return Err(invalid());
        }
        let (name, rest) = text.split_at(text.find([' ', '\t']).unwrap_or(text.len()));
        let Some(image) = ["findstr.exe", "sort.exe", "fc.exe"]
            .into_iter()
            .find(|image| {
                name.eq_ignore_ascii_case(image)
                    || name.eq_ignore_ascii_case(image.trim_end_matches(".exe"))
            })
        else {
            return Ok(Self(Kind::Script(script.into())));
        };
        let args = literal_arguments(rest)?;
        Ok(Self(Kind::Utility { image, args }))
    }

    pub(in crate::appcontainer) fn pin(&self) -> io::Result<Image> {
        match &self.0 {
            Kind::Script(_) => Image::installed(),
            Kind::Utility { image, .. } => Image::system(image),
        }
    }

    pub(in crate::appcontainer) fn program<'a>(&'a self, image: &'a Image) -> Program<'a> {
        match &self.0 {
            Kind::Script(script) => Program::Script(image, script),
            Kind::Utility { args, .. } => Program::Executable(image, args),
        }
    }
}

fn literal_arguments(mut text: &str) -> io::Result<Vec<OsString>> {
    // Keep this route free of command expansion, secondary programs,
    // redirections and cmd metacharacters even when they are quoted.
    if text.contains(['%', '!', '^', '&', '|', '<', '>', '(', ')'])
        || text.chars().any(|ch| ch.is_control() && ch != '\t')
    {
        return Err(invalid());
    }
    let mut args = Vec::new();
    loop {
        text = text.trim_start_matches([' ', '\t']);
        if text.is_empty() {
            return Ok(args);
        }
        let arg;
        if let Some(quoted) = text.strip_prefix('"') {
            (arg, text) = quoted.split_once('"').ok_or_else(invalid)?;
            if arg.ends_with('\\') || !(text.is_empty() || text.starts_with([' ', '\t'])) {
                return Err(invalid());
            }
        } else {
            (arg, text) = text.split_at(text.find([' ', '\t']).unwrap_or(text.len()));
            if arg.contains('"') {
                return Err(invalid());
            }
        }
        args.push(OsString::from(arg));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn direct_commands_are_pinned_names_with_literal_arguments() {
        let plan =
            Invocation::parse(r#"  FiNdStR.ExE /n "two words" "日本語 dir\data.txt" """#.into())
                .unwrap();
        let Kind::Utility { image, args } = plan.0 else {
            panic!("unrecognized utility")
        };
        assert_eq!(image, "findstr.exe");
        assert_eq!(
            args,
            ["/n", "two words", r"日本語 dir\data.txt", ""].map(OsString::from)
        );
        for command in [
            r".\findstr.exe needle",
            "echo hello&&type a",
            "set /p var=",
            "sorter",
            "dir /b",
        ] {
            assert!(matches!(
                Invocation::parse(command.into()).unwrap().0,
                Kind::Script(_)
            ));
        }
    }

    #[test]
    fn direct_syntax_never_falls_back_to_interpreting_ambiguous_arguments() {
        for arg in [
            r#""a"b"#,
            r#""a\""#,
            r#""unfinished"#,
            "a>b",
            "<b",
            "a|b",
            "a&&b",
            "%PATH%",
            "!value!",
            "^x",
            "(arg)",
            "a\nb",
            "a\0b",
        ] {
            assert!(Invocation::parse(format!("sort {arg}")).is_err(), "{arg}");
        }
    }
}
