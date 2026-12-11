//! What a shell call must look like, and what it must have printed, for the harness to link the
//! pull request it opened (ADR 0043). Nothing here reads a file, runs a process or stores
//! anything; the decision to link is the service's, and every question this module answers with
//! "no" leaves the pull request a candidate the person decides about.
//!
//! The line is deliberately narrow. A call is accepted only when its text is exactly
//!
//! ```text
//! [ cd /absolute/path && ] gh [ -R repo ] pr create <options> [ 2>&1 ]
//! ```
//!
//! so the only thing that can print the pull request's address is that `gh pr create`
//! (the `cd` prints only an error, and then `gh` does not run). Anything else is refused:
//! another command before or after it, a pipe (the output might not be all of it, or all of it
//! from `gh`), a redirection, a substitution, a variable assignment, `env`, a relative or
//! non-literal `cd`, and every option that can make `gh` start an editor or a browser or not
//! create anything. A word that expands a variable is accepted only as the value of an option
//! that takes one, where it cannot become an option itself.

use storage::pull_requests::PullRequestKey;

use super::candidates::scan_text;

/// An accepted `gh pr create` call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct CreateForm {
    /// The literal absolute path of a leading `cd`, if there is one. It has no `.` or `..`.
    pub(crate) dir: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
enum Token {
    /// A word; `expands` is set when it holds `$NAME` or `${NAME}` inside double quotes.
    Word { text: String, expands: bool },
    /// `&&`
    And,
    /// `2>&1`
    StderrToStdout,
}

fn is_name_start(c: char) -> bool {
    c.is_ascii_alphabetic() || c == '_'
}

/// Reads `$NAME` or `${NAME}` at `chars[at]` (a `$`) and returns the index after it.
fn variable_end(chars: &[char], at: usize) -> Option<usize> {
    let mut index = at + 1;
    let braced = chars.get(index) == Some(&'{');
    if braced {
        index += 1;
    }
    if !chars.get(index).copied().is_some_and(is_name_start) {
        return None;
    }
    while chars
        .get(index)
        .is_some_and(|c| c.is_ascii_alphanumeric() || *c == '_')
    {
        index += 1;
    }
    if braced {
        if chars.get(index) != Some(&'}') {
            return None;
        }
        index += 1;
    }
    Some(index)
}

/// Splits `command` into words and the two operators of the accepted form. Anything else a shell
/// would give a meaning (a pipe, another redirection, `;`, `&`, a subshell, a substitution, a
/// glob, `~`, a comment, a line break, an unterminated quote) makes the whole text `None`.
fn command_tokens(command: &str) -> Option<Vec<Token>> {
    let chars: Vec<char> = command
        .trim_matches([' ', '\t', '\n', '\r'])
        .chars()
        .collect();
    let mut tokens = Vec::new();
    let mut word = String::new();
    let (mut present, mut expands, mut quote) = (false, false, None::<char>);
    let mut index = 0;
    let flush =
        |tokens: &mut Vec<Token>, word: &mut String, present: &mut bool, expands: &mut bool| {
            if *present {
                tokens.push(Token::Word {
                    text: std::mem::take(word),
                    expands: std::mem::replace(expands, false),
                });
                *present = false;
            }
        };
    while let Some(&c) = chars.get(index) {
        if matches!(c, '\n' | '\r') {
            return None;
        }
        if quote == Some('\'') {
            if c == '\'' {
                quote = None;
            } else {
                word.push(c);
            }
            index += 1;
        } else if c == '\\' {
            let next = *chars.get(index + 1)?;
            if matches!(next, '\n' | '\r')
                || quote == Some('"') && !matches!(next, '\\' | '"' | '$' | '`')
            {
                return None;
            }
            word.push(next);
            present = true;
            index += 2;
        } else if c == '`' {
            return None;
        } else if c == '$' {
            if quote != Some('"') {
                return None;
            }
            let end = variable_end(&chars, index)?;
            word.extend(&chars[index..end]);
            expands = true;
            present = true;
            index = end;
        } else if quote == Some('"') {
            if c == '"' {
                quote = None;
            } else {
                word.push(c);
            }
            index += 1;
        } else {
            match c {
                '\'' | '"' => {
                    quote = Some(c);
                    present = true;
                    index += 1;
                }
                ' ' | '\t' => {
                    flush(&mut tokens, &mut word, &mut present, &mut expands);
                    index += 1;
                }
                '&' if !present && chars.get(index + 1) == Some(&'&') => {
                    tokens.push(Token::And);
                    index += 2;
                }
                '2' if !present
                    && chars[index..].starts_with(&['2', '>', '&', '1'])
                    && chars
                        .get(index + 4)
                        .is_none_or(|next| matches!(next, ' ' | '\t')) =>
                {
                    tokens.push(Token::StderrToStdout);
                    index += 4;
                }
                '|' | '&' | ';' | '(' | ')' | '{' | '}' | '<' | '>' | '#' | '*' | '?' | '['
                | ']' | '~' => return None,
                _ => {
                    word.push(c);
                    present = true;
                    index += 1;
                }
            }
        }
    }
    if quote.is_some() {
        return None;
    }
    flush(&mut tokens, &mut word, &mut present, &mut expands);
    Some(tokens)
}

/// The options of `gh pr create` that take a value, which is the next word (or the text after
/// `=`). A word that expands a variable may only be such a value.
const VALUE_OPTIONS: &[&str] = &[
    "-a",
    "--assignee",
    "--attach",
    "-B",
    "--base",
    "-b",
    "--body",
    "-F",
    "--body-file",
    "-H",
    "--head",
    "-l",
    "--label",
    "-m",
    "--milestone",
    "-p",
    "--project",
    "-r",
    "--reviewer",
    "-T",
    "--template",
    "-t",
    "--title",
];

/// Options that start an editor or a browser, print instead of creating, or are `gh`'s own help.
fn refused_option(word: &str) -> bool {
    let name = word.split('=').next().unwrap_or(word);
    if matches!(
        name,
        "--help" | "--dry-run" | "--web" | "--editor" | "--fill-verbose"
    ) {
        return true;
    }
    word.starts_with('-') && !word.starts_with("--") && word[1..].contains(['h', 'w', 'e'])
}

/// An absolute path with no `.`, `..` or empty component and no variable in it.
fn literal_absolute_path(text: &str) -> bool {
    text.starts_with('/')
        && !text.contains(['$', '\0'])
        && text[1..].split('/').all(|part| !matches!(part, "." | ".."))
        && !text.contains("//")
}

/// Whether `command` is exactly the accepted form, and its leading `cd`.
pub(crate) fn create_form(command: &str) -> Option<CreateForm> {
    let tokens = command_tokens(command)?;
    let mut tokens = tokens.into_iter();
    let word = |token: Option<Token>| match token {
        Some(Token::Word {
            text,
            expands: false,
        }) => Some(text),
        _ => None,
    };
    let mut dir = None;
    let first = word(tokens.next())?;
    let program = if first == "cd" {
        let path = word(tokens.next())?;
        if !literal_absolute_path(&path) || tokens.next() != Some(Token::And) {
            return None;
        }
        dir = Some(path);
        word(tokens.next())?
    } else {
        first
    };
    if program != "gh" {
        return None;
    }
    loop {
        match tokens.next()? {
            Token::Word {
                text,
                expands: false,
            } if text == "pr" => break,
            Token::Word {
                text,
                expands: false,
            } if matches!(text.as_str(), "-R" | "--repo") => {
                word(tokens.next())?;
            }
            Token::Word {
                text,
                expands: false,
            } if text.starts_with("--repo=") => {}
            _ => return None,
        }
    }
    if word(tokens.next())? != "create" {
        return None;
    }
    let mut after_value_option = false;
    while let Some(token) = tokens.next() {
        match token {
            Token::StderrToStdout => {
                if tokens.next().is_some() {
                    return None;
                }
            }
            Token::And => return None,
            Token::Word { text, expands } => {
                let attached = text
                    .split_once('=')
                    .filter(|(name, _)| name.starts_with("--") && VALUE_OPTIONS.contains(name));
                if expands {
                    let ok = after_value_option
                        || attached
                            .is_some_and(|(_, value)| !value.is_empty() && !text.starts_with('$'));
                    if !ok {
                        return None;
                    }
                } else if !after_value_option && refused_option(&text) {
                    return None;
                }
                after_value_option = !after_value_option && VALUE_OPTIONS.contains(&text.as_str());
            }
        }
    }
    Some(CreateForm { dir })
}

/// What `gh` printed when a pull request for the branch already exists:
/// `a pull request for branch "<head>" into branch "<base>" already exists:` and, on the next
/// line, its address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ExistsNotice {
    /// The head the message names: `branch`, or `owner:branch` for a fork.
    pub(crate) head: String,
    /// The base branch the message names.
    pub(crate) base: String,
}

fn exists_notice_of(line: &str) -> Option<ExistsNotice> {
    let rest = line.strip_prefix("a pull request for branch \"")?;
    let (head, rest) = rest.split_once("\" into branch \"")?;
    let base = rest.strip_suffix("\" already exists:")?;
    let plain = |text: &str| !text.is_empty() && !text.contains(['"', '\\']);
    (plain(head) && plain(base)).then(|| ExistsNotice {
        head: head.to_owned(),
        base: base.to_owned(),
    })
}

/// The one pull request a complete output of an accepted call names, and the "already exists"
/// notice that immediately precedes its address, if it has one. `None` when the output names no
/// pull request or more than one.
pub(crate) fn analyze_created_output(text: &str) -> Option<(PullRequestKey, Option<ExistsNotice>)> {
    let mut keys = scan_text(text);
    if keys.len() != 1 {
        return None;
    }
    let key = keys.remove(0);
    let mut lines = text
        .lines()
        .map(|line| line.strip_suffix('\r').unwrap_or(line));
    let mut previous = lines.next();
    let mut notice = None;
    for line in lines {
        if line.starts_with("https://github.com/")
            && !line.contains(char::is_whitespace)
            && scan_text(line) == [key.clone()]
        {
            notice = previous.and_then(exists_notice_of);
        }
        previous = Some(line);
    }
    Some((key, notice))
}

#[cfg(test)]
mod tests;
