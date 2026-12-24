use std::{
    ffi::OsString,
    fs::File,
    io::{self, Read},
};

use clap::{Arg, Command, builder::ValueRange};

use crate::error::{Result, parameter};

pub const MAX_PARAM_FILE_BYTES: usize = 1024 * 1024;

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

fn read_bounded(reader: impl Read, max_bytes: usize, label: &str) -> Result<String> {
    let mut bytes = Vec::new();
    reader
        .take(max_bytes as u64 + 1)
        .read_to_end(&mut bytes)
        .map_err(|error| {
            parameter(format!(
                "Error parsing parameter: Unable to load paramfile {label}: {error}"
            ))
        })?;
    if bytes.len() > max_bytes {
        return Err(parameter(format!(
            "Error parsing parameter: paramfile {label} exceeds {max_bytes} bytes"
        )));
    }
    String::from_utf8(bytes).map_err(|error| {
        parameter(format!(
            "Error parsing parameter: Unable to load paramfile {label}: {error}"
        ))
    })
}

/// Reads a `file://` parameter value. Standard input is read from the inherited file descriptor
/// rather than reopening `/dev/stdin`, which can fail with `Permission denied` on SSH pipes.
fn expand_file_value_with<R: Read>(
    value: &str,
    stdin_consumed: &mut bool,
    stdin: &mut R,
) -> Result<Option<String>> {
    let Some(path) = value.strip_prefix("file://") else {
        return Ok(None);
    };
    if matches!(path, "/dev/stdin" | "/dev/fd/0" | "/proc/self/fd/0") {
        if *stdin_consumed {
            return Err(parameter(
                "Error parsing parameter: standard input cannot be read more than once in a single command",
            ));
        }
        *stdin_consumed = true;
        return read_bounded(stdin, MAX_PARAM_FILE_BYTES, value).map(Some);
    }
    let file = File::open(path).map_err(|error| {
        parameter(format!(
            "Error parsing parameter: Unable to load paramfile {value}: {error}"
        ))
    })?;
    read_bounded(file, MAX_PARAM_FILE_BYTES, value).map(Some)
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

fn is_negative_number(value: &str) -> bool {
    let Some(rest) = value.strip_prefix('-') else {
        return false;
    };
    !rest.is_empty()
        && rest
            .bytes()
            .all(|byte| byte.is_ascii_digit() || byte == b'.')
}

fn can_consume_value(arg: &Arg, range: &ValueRange, value: &str) -> bool {
    if value == "--" {
        return false;
    }
    let allowed_shape = value == "-"
        || !value.starts_with('-')
        || (arg.is_allow_negative_numbers_set() && is_negative_number(value))
        || arg.is_allow_hyphen_values_set();
    if !allowed_shape {
        return false;
    }
    range.min_values() > 0
        || arg
            .get_possible_values()
            .iter()
            .any(|possible| possible.matches(value, false))
}

pub const NO_PARAMFILE_ENV: &str = "RELAYKIT_NO_PARAMFILE";
const NO_PARAMFILE_FLAG: &str = "no-paramfile";

/// Any value other than an empty string, `0`, or `false` disables `file://` expansion.
fn env_disables_paramfile(value: Option<OsString>) -> bool {
    value.is_some_and(|value| {
        !value.is_empty() && value != "0" && !value.eq_ignore_ascii_case("false")
    })
}

/// Expands `file://` values unless disabled, and rewrites a trailing `help` subcommand token into
/// `--help`.
pub fn prepare(root: &Command, raw: Vec<OsString>) -> Result<Vec<String>> {
    let expand = !env_disables_paramfile(std::env::var_os(NO_PARAMFILE_ENV));
    prepare_with_stdin(root, raw, &mut io::stdin().lock(), expand)
}

pub(crate) fn prepare_with_stdin<R: Read>(
    root: &Command,
    raw: Vec<OsString>,
    stdin: &mut R,
    expand: bool,
) -> Result<Vec<String>> {
    let raw = raw
        .into_iter()
        .map(|token| {
            token
                .into_string()
                .map_err(|_| parameter("argument is not UTF-8"))
        })
        .collect::<Result<Vec<_>>>()?;
    // The flag can follow the values it protects, so find it before reading any file.
    let (argv, disabled) = rewrite(root, raw.clone(), &mut |_| Ok(None))?;
    if disabled || !expand {
        return Ok(argv);
    }
    let mut stdin_consumed = false;
    let (argv, _) = rewrite(root, raw, &mut |value| {
        expand_file_value_with(value, &mut stdin_consumed, stdin)
    })?;
    Ok(argv)
}

/// Rewrites `raw` and reports whether `--no-paramfile` occurs in option position.
fn rewrite(
    root: &Command,
    raw: Vec<String>,
    expand_value: &mut dyn FnMut(&str) -> Result<Option<String>>,
) -> Result<(Vec<String>, bool)> {
    let mut tokens = raw.into_iter().peekable();
    let mut no_paramfile = false;
    let mut argv = tokens.next().into_iter().collect::<Vec<_>>();
    let mut command = root;
    let mut saw_command_arg = false;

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
                no_paramfile |= name == NO_PARAMFILE_FLAG;
                if !arg.is_global_set() {
                    saw_command_arg = true;
                }
                let range = value_range(arg);
                if range.takes_values() {
                    if let Some(value) = inline {
                        let expanded = expand_value(value)?;
                        let final_value = expanded.as_deref().unwrap_or(value);
                        argv.push(format!("--{name}={final_value}"));
                        continue;
                    }
                    let mut taken = 0;
                    let mut attached = false;
                    let option_index = argv.len();
                    let name = name.to_owned();
                    argv.push(token);
                    while taken < range.max_values()
                        && tokens
                            .peek()
                            .is_some_and(|value| can_consume_value(arg, &range, value))
                    {
                        let value = tokens.next().expect("peeked value token");
                        let expanded = expand_value(&value)?;
                        if attached || expanded.is_some() {
                            // Keep expanded values attached to their own option even when the
                            // file begins with dashes or equals "help".
                            attached = true;
                            let pair = format!("--{name}={}", expanded.unwrap_or(value));
                            if taken == 0 {
                                argv[option_index] = pair;
                            } else {
                                argv.push(pair);
                            }
                        } else {
                            argv.push(value);
                        }
                        taken += 1;
                    }
                    continue;
                }
                argv.push(token);
                continue;
            }
            saw_command_arg = true;
            argv.push(token);
            continue;
        }
        if !saw_command_arg && token == "help" && tokens.peek().is_none() {
            argv.push("--help".to_owned());
            continue;
        }
        if let Some(subcommand) = command.find_subcommand(&token) {
            command = subcommand;
        } else {
            saw_command_arg = true;
        }
        argv.push(token);
    }
    Ok((argv, no_paramfile))
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::{CommandFactory, Parser};
    use std::io::Cursor;

    fn root_command() -> Command {
        let mut root = crate::Cli::command();
        root.build();
        root
    }

    fn to_os(args: &[&str]) -> Vec<OsString> {
        args.iter().map(OsString::from).collect()
    }

    #[test]
    fn pascal_case_joins_kebab_words() {
        assert_eq!(pascal_case("manifest-file"), "ManifestFile");
        assert_eq!(pascal_case("cc"), "Cc");
    }

    #[test]
    fn rewrites_trailing_help_at_every_command_level() {
        let root = root_command();
        for (input, expected) in [
            (&["relaykit", "help"][..], &["relaykit", "--help"][..]),
            (
                &["relaykit", "gateway", "help"][..],
                &["relaykit", "gateway", "--help"][..],
            ),
            (
                &["relaykit", "telegram", "help"][..],
                &["relaykit", "telegram", "--help"][..],
            ),
            (
                &["relaykit", "gateway", "validate-config", "help"][..],
                &["relaykit", "gateway", "validate-config", "--help"][..],
            ),
            (
                &["relaykit", "telegram", "send-message", "help"][..],
                &["relaykit", "telegram", "send-message", "--help"][..],
            ),
        ] {
            let prepared =
                prepare_with_stdin(&root, to_os(input), &mut Cursor::new(Vec::new()), true)
                    .unwrap();
            assert_eq!(prepared, expected);
        }
    }

    #[test]
    fn preserves_literal_help_and_inline_dashed_option_values() {
        let root = root_command();
        let argv = prepare_with_stdin(
            &root,
            to_os(&[
                "relaykit",
                "telegram",
                "send-message",
                "--chat-id",
                "-1001",
                "--text",
                "help",
            ]),
            &mut Cursor::new(Vec::new()),
            true,
        )
        .unwrap();
        let cli = crate::Cli::try_parse_from(&argv).unwrap();
        let crate::Command::Telegram(crate::TelegramCommand::Send(args)) = cli.command else {
            panic!("expected telegram send-message");
        };
        assert_eq!(args.chat_id, "-1001");
        assert_eq!(args.text, "help");

        let inline_argv = prepare_with_stdin(
            &root,
            to_os(&[
                "relaykit",
                "telegram",
                "send-message",
                "--chat-id=-1001",
                "--text=--foo",
            ]),
            &mut Cursor::new(Vec::new()),
            true,
        )
        .unwrap();
        let inline_cli = crate::Cli::try_parse_from(&inline_argv).unwrap();
        let crate::Command::Telegram(crate::TelegramCommand::Send(inline_args)) =
            inline_cli.command
        else {
            panic!("expected telegram send-message");
        };
        assert_eq!(inline_args.text, "--foo");
    }

    #[test]
    fn reads_inherited_stdin_once_and_rejects_oversized_paramfiles() {
        let root = root_command();
        let argv = prepare_with_stdin(
            &root,
            to_os(&[
                "relaykit",
                "telegram",
                "send-message",
                "--chat-id",
                "1",
                "--text",
                "file:///dev/stdin",
            ]),
            &mut Cursor::new(b"hello from stdin".to_vec()),
            true,
        )
        .unwrap();
        let cli = crate::Cli::try_parse_from(&argv).unwrap();
        let crate::Command::Telegram(crate::TelegramCommand::Send(args)) = cli.command else {
            panic!("expected telegram send-message");
        };
        assert_eq!(args.text, "hello from stdin");

        let twice = prepare_with_stdin(
            &root,
            to_os(&[
                "relaykit",
                "telegram",
                "send-message",
                "--chat-id",
                "file:///dev/stdin",
                "--text",
                "file:///dev/stdin",
            ]),
            &mut Cursor::new(b"123".to_vec()),
            true,
        )
        .unwrap_err();
        assert_eq!(twice.exit_code(), 252);

        let oversized = prepare_with_stdin(
            &root,
            to_os(&[
                "relaykit",
                "telegram",
                "send-message",
                "--chat-id",
                "1",
                "--text",
                "file:///dev/stdin",
            ]),
            &mut Cursor::new(vec![b'a'; MAX_PARAM_FILE_BYTES + 1]),
            true,
        )
        .unwrap_err();
        assert_eq!(oversized.exit_code(), 252);
        assert!(oversized.message().contains("exceeds"));
    }

    #[test]
    fn no_paramfile_keeps_file_values_literal_in_any_position() {
        let root = root_command();
        let value = "file:///nonexistent/relaykit";
        let send = ["telegram", "send-message", "--chat-id", "1", "--text"];
        let run = |args: Vec<&str>, expand| {
            prepare_with_stdin(&root, to_os(&args), &mut Cursor::new(Vec::new()), expand)
        };
        let base = [&["relaykit"][..], &send, &[value]].concat();
        for args in [
            [&["relaykit", "--no-paramfile"][..], &send, &[value]].concat(),
            [&base[..], &["--no-paramfile"]].concat(),
        ] {
            assert_eq!(run(args.clone(), true).unwrap(), args);
            assert!(crate::Cli::try_parse_from(&args).unwrap().no_paramfile);
        }
        assert_eq!(run(base.clone(), false).unwrap(), base);

        // The flag spelled inside a value slot is message text, not an option.
        let inline = [
            "relaykit",
            "telegram",
            "send-message",
            "--text=--no-paramfile",
            "--chat-id",
            value,
        ];
        assert_eq!(run(inline.to_vec(), true).unwrap_err().exit_code(), 252);

        for (value, disabled) in [("", false), ("0", false), ("FALSE", false), ("1", true)] {
            assert_eq!(env_disables_paramfile(Some(value.into())), disabled);
        }
        assert!(!env_disables_paramfile(None));
    }

    mod pbt {
        use super::*;
        use proptest::prelude::*;

        fn adversarial_text_strategy() -> impl Strategy<Value = String> {
            prop_oneof![
                "--[a-zA-Z0-9=_/-]{0,20}",
                "-[a-zA-Z0-9=_/-]{1,20}",
                "=[a-zA-Z0-9=_/-]{0,20}",
                "file://[a-zA-Z0-9._/-]{0,20}",
                Just("help".to_owned()),
                Just("--help".to_owned()),
                Just("--".to_owned()),
                Just("-".to_owned()),
                any::<String>(),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig {
                cases: 256,
                failure_persistence: None,
                .. ProptestConfig::default()
            })]

            #[test]
            fn prepare_parses_arbitrary_send_message_permutations_and_stdin_literals(
                text_val in adversarial_text_strategy(),
                chat_num in -1_000_000_000_000i64..1_000_000_000_000i64,
                thread_num in prop::option::of(1i64..1_000_000i64),
                inline_chat in any::<bool>(),
                inline_text in any::<bool>(),
                use_stdin_for_text in any::<bool>(),
                debug_pos in 0usize..3,
                output_fmt in prop_oneof![Just("json"), Just("text"), Just("table")],
            ) {
                let root = root_command();
                let chat_str = chat_num.to_string();
                let mut raw = vec![OsString::from("relaykit")];
                if debug_pos == 0 {
                    raw.push(OsString::from("--debug"));
                    raw.push(OsString::from(format!("--output={output_fmt}")));
                }
                raw.push(OsString::from("telegram"));
                if debug_pos == 1 {
                    raw.push(OsString::from("--debug"));
                    raw.push(OsString::from("--output"));
                    raw.push(OsString::from(output_fmt));
                }
                raw.push(OsString::from("send-message"));
                if debug_pos == 2 {
                    raw.push(OsString::from("--debug"));
                    raw.push(OsString::from("--output"));
                    raw.push(OsString::from(output_fmt));
                }

                if inline_chat {
                    raw.push(OsString::from(format!("--chat-id={chat_str}")));
                } else {
                    raw.push(OsString::from("--chat-id"));
                    raw.push(OsString::from(&chat_str));
                }

                if let Some(tid) = thread_num {
                    raw.push(OsString::from("--thread-id"));
                    raw.push(OsString::from(tid.to_string()));
                }

                let stdin_bytes = if use_stdin_for_text || text_val.starts_with("file://") {
                    let arg = "file:///dev/stdin";
                    if inline_text {
                        raw.push(OsString::from(format!("--text={arg}")));
                    } else {
                        raw.push(OsString::from("--text"));
                        raw.push(OsString::from(arg));
                    }
                    text_val.as_bytes().to_vec()
                } else {
                    // Without `file://`, arbitrary leading `-` values require `--text=value`.
                    if inline_text || text_val.starts_with('-') {
                        raw.push(OsString::from(format!("--text={text_val}")));
                    } else {
                        raw.push(OsString::from("--text"));
                        raw.push(OsString::from(&text_val));
                    }
                    Vec::new()
                };

                let argv = prepare_with_stdin(&root, raw, &mut Cursor::new(stdin_bytes), true).unwrap();
                let parsed = crate::Cli::try_parse_from(&argv).unwrap();
                prop_assert!(parsed.debug);
                let crate::Command::Telegram(crate::TelegramCommand::Send(args)) = parsed.command else {
                    prop_assert!(false, "unexpected parsed command variant");
                    unreachable!();
                };
                prop_assert_eq!(args.chat_id, chat_str);
                prop_assert_eq!(args.text, text_val);
                prop_assert_eq!(args.thread_id, thread_num);
            }
        }
    }
}
