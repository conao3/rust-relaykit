use std::{ffi::OsString, fs};

use clap::{Arg, Command, builder::ValueRange};

use crate::error::{Result, parameter};

pub fn pascal_case(kebab: &str) -> String {
    kebab
        .split('-')
        .map(|word| {
            let mut chars = word.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().chain(chars).collect(),
                None => String::new(),
            }
        })
        .collect()
}

fn expand_file_value(value: &str) -> Result<Option<String>> {
    value
        .strip_prefix("file://")
        .map(|path| {
            fs::read_to_string(path).map_err(|error| {
                parameter(format!(
                    "Error parsing parameter: Unable to load paramfile {value}: {error}"
                ))
            })
        })
        .transpose()
}

fn find_long<'a>(command: &'a Command, name: &str) -> Option<&'a Arg> {
    command
        .get_arguments()
        .find(|arg| arg.get_long() == Some(name))
}

fn value_range(arg: &Arg) -> ValueRange {
    arg.get_num_args().unwrap_or_else(|| {
        if arg.get_action().takes_values() {
            ValueRange::SINGLE
        } else {
            ValueRange::EMPTY
        }
    })
}

/// Expands `file://` values and rewrites a trailing `help` on an operation into `--help`.
pub fn prepare(root: &Command, raw: Vec<OsString>) -> Result<Vec<String>> {
    let mut tokens = raw
        .into_iter()
        .map(|token| {
            token
                .into_string()
                .map_err(|_| parameter("argument is not UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?
        .into_iter()
        .peekable();
    let mut argv = tokens.next().into_iter().collect::<Vec<_>>();

    let mut command = root;
    let mut has_subcommand = false;
    while let Some(token) = tokens.next() {
        if token == "--" {
            argv.push(token);
            argv.extend(tokens);
            break;
        }
        if let Some(long) = token.strip_prefix("--") {
            let (name, inline) = long
                .split_once('=')
                .map_or((long, None), |(name, value)| (name, Some(value)));
            if let Some(arg) = find_long(command, name) {
                let range = value_range(arg);
                if range.takes_values() {
                    if let Some(value) = inline {
                        if let Some(expanded) = expand_file_value(value)? {
                            argv.push(format!("--{name}={expanded}"));
                            continue;
                        }
                    } else if let Some(value) = tokens.peek() {
                        if let Some(expanded) = expand_file_value(value)? {
                            // Keep the expanded value attached to its own option even if
                            // the file starts with a dash or contains the word "help".
                            argv.push(format!("--{name}={expanded}"));
                            tokens.next();
                            continue;
                        }
                        argv.push(token);
                        for _ in 0..range.max_values() {
                            let Some(value) = tokens.next_if(|value| {
                                !value.starts_with("--")
                                    && (range.min_values() > 0
                                        || arg
                                            .get_possible_values()
                                            .iter()
                                            .any(|possible| possible.matches(value, false)))
                            }) else {
                                break;
                            };
                            argv.push(value);
                        }
                        continue;
                    }
                }
            }
        } else if let Some(subcommand) = command.find_subcommand(&token) {
            command = subcommand;
            has_subcommand = true;
        } else if token == "help" && has_subcommand && !command.has_subcommands() {
            argv.push("--help".to_owned());
            continue;
        }
        argv.push(token);
    }
    Ok(argv)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pascal_case_joins_kebab_words() {
        assert_eq!(pascal_case("manifest-file"), "ManifestFile");
        assert_eq!(pascal_case("cc"), "Cc");
    }
}
