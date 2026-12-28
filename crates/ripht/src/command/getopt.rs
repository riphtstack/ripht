//! php-cli's option scanner (`main/getopt.c`, PHP License 3.01) and its option
//! table (`sapi/cli/php_cli.c` `OPTIONS`), ported so a command line reads as
//! php reads it: the same options, the same operand forms (`-dfoo`, `-d foo`,
//! `--define=foo`, bundled `-nr code`), and the same error positions.

use std::ffi::{OsStr, OsString};

/// Codes php gives the options that have no short form.
pub(super) const RFUNCTION: u8 = 10;
pub(super) const RCLASS: u8 = 11;
pub(super) const REXTENSION: u8 = 12;
pub(super) const RZENDEXTENSION: u8 = 13;
pub(super) const REXTINFO: u8 = 14;
pub(super) const INI: u8 = 15;
pub(super) const REPEAT: u8 = 16;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Operand {
    None,
    Required,
    /// Only in the attached form, `--ini=diff`.
    Optional,
}

struct Opt {
    code: u8,
    name: &'static str,
    operand: Operand,
}

const fn opt(code: u8, operand: Operand, name: &'static str) -> Opt {
    Opt {
        code,
        name,
        operand,
    }
}

/// `OPTIONS` in php-cli 8.5 and 8.6, in its order: the long-name lookup takes
/// the first match.
const OPTIONS: &[Opt] = &[
    opt(b'a', Operand::None, "interactive"),
    opt(b'B', Operand::Required, "process-begin"),
    opt(b'C', Operand::None, "no-chdir"),
    opt(b'c', Operand::Required, "php-ini"),
    opt(b'd', Operand::Required, "define"),
    opt(b'E', Operand::Required, "process-end"),
    opt(b'e', Operand::None, "profile-info"),
    opt(b'F', Operand::Required, "process-file"),
    opt(b'f', Operand::Required, "file"),
    opt(b'h', Operand::None, "help"),
    opt(b'i', Operand::None, "info"),
    opt(b'l', Operand::None, "syntax-check"),
    opt(b'm', Operand::None, "modules"),
    opt(b'n', Operand::None, "no-php-ini"),
    opt(b'q', Operand::None, "no-header"),
    opt(b'R', Operand::Required, "process-code"),
    opt(b'H', Operand::None, "hide-args"),
    opt(b'r', Operand::Required, "run"),
    opt(b's', Operand::None, "syntax-highlight"),
    opt(b's', Operand::None, "syntax-highlighting"),
    opt(b'S', Operand::Required, "server"),
    opt(b't', Operand::Required, "docroot"),
    opt(b'w', Operand::None, "strip"),
    opt(b'?', Operand::None, "usage"),
    opt(b'v', Operand::None, "version"),
    opt(RFUNCTION, Operand::Required, "rf"),
    opt(RFUNCTION, Operand::Required, "rfunction"),
    opt(RCLASS, Operand::Required, "rc"),
    opt(RCLASS, Operand::Required, "rclass"),
    opt(REXTENSION, Operand::Required, "re"),
    opt(REXTENSION, Operand::Required, "rextension"),
    opt(RZENDEXTENSION, Operand::Required, "rz"),
    opt(RZENDEXTENSION, Operand::Required, "rzendextension"),
    opt(REXTINFO, Operand::Required, "ri"),
    opt(REXTINFO, Operand::Required, "rextinfo"),
    opt(INI, Operand::Optional, "ini"),
    opt(REPEAT, Operand::Required, "repeat"),
];

/// `OPTIONS` in php-cli 8.4: `-z` loads a Zend extension, and `--ini` takes no
/// operand.
const OPTIONS_8_4: &[Opt] = &[
    opt(b'a', Operand::None, "interactive"),
    opt(b'B', Operand::Required, "process-begin"),
    opt(b'C', Operand::None, "no-chdir"),
    opt(b'c', Operand::Required, "php-ini"),
    opt(b'd', Operand::Required, "define"),
    opt(b'E', Operand::Required, "process-end"),
    opt(b'e', Operand::None, "profile-info"),
    opt(b'F', Operand::Required, "process-file"),
    opt(b'f', Operand::Required, "file"),
    opt(b'h', Operand::None, "help"),
    opt(b'i', Operand::None, "info"),
    opt(b'l', Operand::None, "syntax-check"),
    opt(b'm', Operand::None, "modules"),
    opt(b'n', Operand::None, "no-php-ini"),
    opt(b'q', Operand::None, "no-header"),
    opt(b'R', Operand::Required, "process-code"),
    opt(b'H', Operand::None, "hide-args"),
    opt(b'r', Operand::Required, "run"),
    opt(b's', Operand::None, "syntax-highlight"),
    opt(b's', Operand::None, "syntax-highlighting"),
    opt(b'S', Operand::Required, "server"),
    opt(b't', Operand::Required, "docroot"),
    opt(b'w', Operand::None, "strip"),
    opt(b'?', Operand::None, "usage"),
    opt(b'v', Operand::None, "version"),
    opt(b'z', Operand::Required, "zend-extension"),
    opt(RFUNCTION, Operand::Required, "rf"),
    opt(RFUNCTION, Operand::Required, "rfunction"),
    opt(RCLASS, Operand::Required, "rc"),
    opt(RCLASS, Operand::Required, "rclass"),
    opt(REXTENSION, Operand::Required, "re"),
    opt(REXTENSION, Operand::Required, "rextension"),
    opt(RZENDEXTENSION, Operand::Required, "rz"),
    opt(RZENDEXTENSION, Operand::Required, "rzendextension"),
    opt(REXTINFO, Operand::Required, "ri"),
    opt(REXTINFO, Operand::Required, "rextinfo"),
    opt(INI, Operand::None, "ini"),
    opt(REPEAT, Operand::Required, "repeat"),
];

/// A CLI option error matching the exact argument and character positions
/// reported by stock `php`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OptionError {
    /// 1-based argument index (counting the executable name as `0`).
    pub argument: usize,
    /// 1-based byte offset of the offending option character within the argument.
    pub column: usize,
    /// Why `php` rejected the option.
    pub kind: OptionErrorKind,
}

impl OptionError {
    /// Formats `php`'s exact diagnostic message (`main/getopt.c`
    /// `php_opt_error`) without a trailing newline, preserving the raw option
    /// byte even if it is not valid UTF-8.
    #[must_use]
    pub fn message(&self) -> Vec<u8> {
        let mut message = format!(
            "Error in argument {}, char {}: ",
            self.argument, self.column
        )
        .into_bytes();
        match self.kind {
            OptionErrorKind::NotFound(byte) => {
                message.extend_from_slice(b"option not found ");
                message.push(byte);
            }
            OptionErrorKind::MissingOperand(byte) => {
                message.extend_from_slice(b"no argument for option ");
                message.push(byte);
            }
            OptionErrorKind::Colon => message.extend_from_slice(b": in flags"),
        }
        message
    }
}

impl std::fmt::Display for OptionError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&String::from_utf8_lossy(&self.message()))
    }
}

/// Specific reason `php`'s option scanner rejected a CLI flag.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum OptionErrorKind {
    /// No `php` short option matches this byte.
    NotFound(u8),
    /// The option requires an operand and none followed.
    ///
    /// Matching stock `php`, an unknown long option (such as `--bogus`) also
    /// produces this variant with the offending byte at the current scan column.
    MissingOperand(u8),
    /// `-:` was supplied, which `php` rejects as a colon in option flags.
    Colon,
}

/// One step of the scan.
pub(super) enum Scanned {
    /// An option and, when it takes one, its operand.
    Option {
        code: u8,
        operand: Option<OsString>,
    },
    Invalid(OptionError),
    /// Options ended: at a non-option, a lone `-`, after `--`, or at the end.
    End,
}

/// The scanner over `args`, which follow the program name.
pub(super) struct Getopt<'a> {
    args: &'a [OsString],
    options: &'static [Opt],
    /// `args[next - 1]` is php's `argv[optind]`.
    next: usize,
    optchr: usize,
    dash: bool,
}

impl<'a> Getopt<'a> {
    pub(super) fn new(args: &'a [OsString]) -> Self {
        let options = if ripht_php_sapi::PHP_VERSION_ID < 80500 {
            OPTIONS_8_4
        } else {
            OPTIONS
        };
        Self {
            args,
            options,
            next: 1,
            optchr: 0,
            dash: false,
        }
    }

    /// php's `optind`: the position of the next argument, counting the
    /// program name as 0.
    pub(super) fn optind(&self) -> usize {
        self.next
    }

    /// The argument the scan will read next, when it is between arguments.
    pub(super) fn peek(&self) -> Option<&'a OsString> {
        if self.dash {
            return None;
        }
        self.args.get(self.next - 1)
    }

    /// Steps over `count` arguments, as when a caller consumed them itself.
    pub(super) fn skip(&mut self, count: usize) {
        debug_assert!(!self.dash);
        self.next += count;
    }

    fn arg(&self, optind: usize) -> &'a [u8] {
        self.args[optind - 1].as_encoded_bytes()
    }

    /// The byte at `index`, or 0 past the end, as C reads its terminator.
    fn byte(&self, optind: usize, index: usize) -> u8 {
        self.arg(optind).get(index).copied().unwrap_or(0)
    }

    fn error(&self, argument: usize, column: usize, kind: OptionErrorKind) -> Scanned {
        Scanned::Invalid(OptionError {
            argument,
            column: column + 1,
            kind,
        })
    }

    pub(super) fn next(&mut self) -> Scanned {
        if self.next > self.args.len() {
            return Scanned::End;
        }
        let optind = self.next;
        if !self.dash && (self.byte(optind, 0) != b'-' || self.byte(optind, 1) == 0) {
            return Scanned::End;
        }

        let mut arg_start;
        let found = if self.byte(optind, 0) == b'-' && self.byte(optind, 1) == b'-' {
            // `--` ends the options when no long name follows it.
            if self.byte(optind, 2) == 0 {
                self.next += 1;
                return Scanned::End;
            }
            let token = self.arg(optind);
            // An `=` in the last byte is part of the name (`memchr` stops
            // short of it), so `--ini=` names no option.
            let name_end = token[2..token.len() - 1]
                .iter()
                .position(|&byte| byte == b'=')
                .map_or(token.len(), |position| position + 2);
            arg_start = if name_end < token.len() { 3 } else { 2 };
            let name = &token[2..name_end];
            let Some(index) = self
                .options
                .iter()
                .position(|option| option.name.as_bytes() == name)
            else {
                self.next += 1;
                return self.error(
                    self.next - 1,
                    self.optchr,
                    OptionErrorKind::MissingOperand(self.byte(self.next - 1, self.optchr)),
                );
            };
            self.optchr = 0;
            self.dash = false;
            arg_start += self.options[index].name.len();
            index
        } else {
            if !self.dash {
                self.dash = true;
                self.optchr = 1;
            }
            if self.byte(optind, self.optchr) == b':' {
                self.dash = false;
                self.next += 1;
                return self.error(self.next - 1, self.optchr, OptionErrorKind::Colon);
            }
            arg_start = 1 + self.optchr;
            let wanted = self.byte(optind, self.optchr);
            let Some(index) = self.options.iter().position(|option| option.code == wanted) else {
                let (argument, char) = (optind, self.optchr);
                if self.byte(optind, self.optchr + 1) == 0 {
                    self.dash = false;
                    self.next += 1;
                } else {
                    self.optchr += 1;
                }
                return self.error(argument, char, OptionErrorKind::NotFound(wanted));
            };
            index
        };

        let option = &self.options[found];
        let long = self.byte(optind, 0) == b'-' && self.byte(optind, 1) == b'-';
        if option.operand != Operand::None {
            self.dash = false;
            let token = self.arg(optind);
            let operand = if arg_start >= token.len() {
                self.next += 1;
                if self.next > self.args.len() {
                    if option.operand == Operand::Required {
                        return self.error(
                            self.next - 1,
                            self.optchr,
                            OptionErrorKind::MissingOperand(self.byte(self.next - 1, self.optchr)),
                        );
                    }
                    None
                } else if option.operand == Operand::Required {
                    self.next += 1;
                    Some(self.args[self.next - 2].clone())
                } else {
                    None
                }
            } else {
                let start = if token[arg_start] == b'=' {
                    arg_start + 1
                } else {
                    arg_start
                };
                self.next += 1;
                Some(attached(&self.args[optind - 1], start))
            };
            return Scanned::Option {
                code: option.code,
                operand,
            };
        }

        // Bundled flags, `-nq`, continue in the same argument.
        if arg_start >= 2 && !long {
            if self.byte(optind, self.optchr + 1) == 0 {
                self.dash = false;
                self.next += 1;
            } else {
                self.optchr += 1;
            }
        } else {
            self.next += 1;
        }
        Scanned::Option {
            code: option.code,
            operand: None,
        }
    }
}

/// The bytes of `arg` from `start`, as the operating system string they came
/// from. Every split happens after an ASCII byte, so the tail stays a valid
/// encoding.
pub(super) fn attached(arg: &OsStr, start: usize) -> OsString {
    let bytes = &arg.as_encoded_bytes()[start..];
    // SAFETY: `bytes` comes from `as_encoded_bytes` and starts after an ASCII
    // byte (an option character, `=`, or a long name), which the encoding's
    // contract allows splitting at.
    unsafe { OsString::from_encoded_bytes_unchecked(bytes.to_vec()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every step of a scan over `args`, written as `code`, `code=operand`,
    /// `error@argument:char:kind`, and finally `end@optind`.
    fn scan(args: &[&str]) -> Vec<String> {
        let args: Vec<OsString> = args.iter().map(OsString::from).collect();
        let mut getopt = Getopt::new(&args);
        let mut steps = Vec::new();
        loop {
            match getopt.next() {
                Scanned::End => {
                    steps.push(format!("end@{}", getopt.optind()));
                    return steps;
                }
                Scanned::Invalid(error) => steps.push(format!(
                    "error@{}:{}:{:?}",
                    error.argument, error.column, error.kind
                )),
                Scanned::Option { code, operand } => steps.push(match operand {
                    Some(operand) => format!("{}={}", label(code), operand.to_string_lossy()),
                    None => label(code),
                }),
            }
        }
    }

    fn label(code: u8) -> String {
        if code.is_ascii_graphic() {
            char::from(code).to_string()
        } else {
            format!("#{code}")
        }
    }

    #[test]
    fn bundled_flags_continue_in_their_argument() {
        assert_eq!(scan(&["-nq", "-C"]), ["n", "q", "C", "end@3"]);
        assert_eq!(scan(&["-nr", "echo 1;"]), ["n", "r=echo 1;", "end@3"]);
        assert_eq!(scan(&["-nrcode"]), ["n", "r=code", "end@2"]);
        // A long flag is its whole argument.
        assert_eq!(
            scan(&["--no-header", "-n", "--no-chdir"]),
            ["q", "n", "C", "end@4"]
        );
    }

    #[test]
    fn operands_attach_follow_or_use_an_equals_sign() {
        assert_eq!(scan(&["-dfoo"]), ["d=foo", "end@2"]);
        assert_eq!(scan(&["-d=foo"]), ["d=foo", "end@2"]);
        assert_eq!(scan(&["-d", "foo", "x"]), ["d=foo", "end@3"]);
        assert_eq!(scan(&["--define=foo"]), ["d=foo", "end@2"]);
        assert_eq!(scan(&["--define", "foo"]), ["d=foo", "end@3"]);
        assert_eq!(scan(&["--define==x"]), ["d=x", "end@2"]);
        assert_eq!(scan(&["-r", "-v"]), ["r=-v", "end@3"]);
    }

    #[test]
    fn an_optional_operand_is_only_ever_attached() {
        if ripht_php_sapi::PHP_VERSION_ID < 80500 {
            // php-cli 8.4's `--ini` takes no operand, so `=diff` is ignored.
            assert_eq!(scan(&["--ini=diff"]), ["#15", "end@2"]);
            return;
        }
        assert_eq!(scan(&["--ini=diff"]), ["#15=diff", "end@2"]);
        assert_eq!(scan(&["--ini", "diff"]), ["#15", "end@2"]);
        assert_eq!(scan(&["--ini"]), ["#15", "end@2"]);
    }

    #[test]
    fn options_end_where_php_ends_them() {
        assert_eq!(scan(&["s.php", "-n"]), ["end@1"]);
        assert_eq!(scan(&["-", "-n"]), ["end@1"]);
        assert_eq!(scan(&["-n", "--", "-n"]), ["n", "end@3"]);
        assert_eq!(scan(&[]), ["end@1"]);
    }

    #[test]
    fn errors_name_php_positions_and_carry_the_character_column() {
        assert_eq!(scan(&["-x"]), ["error@1:2:NotFound(120)", "end@2"]);
        // An unknown flag in a bundle steps over itself and scanning goes on.
        assert_eq!(
            scan(&["-nxq"]),
            ["n", "error@1:3:NotFound(120)", "q", "end@2"]
        );
        assert_eq!(scan(&["-r"]), ["error@1:2:MissingOperand(114)", "end@2"]);
        assert_eq!(
            scan(&["-n", "-d"]),
            ["n", "error@2:2:MissingOperand(100)", "end@3"]
        );
        assert_eq!(scan(&["--rf"]), ["error@1:1:MissingOperand(45)", "end@2"]);
        assert_eq!(scan(&["-:"]), ["error@1:2:Colon", "end@2"]);
        assert_eq!(scan(&["-n:"]), ["n", "error@1:3:Colon", "end@2"]);
        // A long name php does not know reads its own `-` at the column the
        // last bundle left behind.
        assert_eq!(
            scan(&["--bogus"]),
            ["error@1:1:MissingOperand(45)", "end@2"]
        );
        assert_eq!(
            scan(&["-nq", "--bogus"]),
            ["n", "q", "error@2:3:MissingOperand(98)", "end@3"]
        );
        // `memchr` stops short of the last byte, so `--ini=` names nothing.
        assert_eq!(scan(&["--ini="]), ["error@1:1:MissingOperand(45)", "end@2"]);
    }
}
