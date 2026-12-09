mod audit;
mod boot;
mod btrfs;
mod config;
mod error;
mod fs_copy;
mod history;
mod lock_ns;
mod promote;
mod rebase;
mod spec;
mod sync;
mod tx;

use config::parse_cmdline;
use error::{RasaError, Result};
use lock_ns::RasaContext;
use std::env;
use std::process;

#[derive(Clone, Copy, PartialEq, Eq)]
enum OptKind {
    Flag,
    Value,
}

struct OptSpec {
    id: &'static str,
    short: Option<&'static str>,
    long: Option<&'static str>,
    arg_name: Option<&'static str>,
    description: &'static str,
    kind: OptKind,
}

struct SubcommandSpec {
    name: &'static str,
    usage: &'static str,
    summary: &'static str,
    options: &'static [OptSpec],
    stop_flags_at_positional: bool,
}

const SPEC_STATUS: SubcommandSpec = SubcommandSpec {
    name: "status",
    usage: "status",
    summary: "Show current system and transaction status",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_TX: SubcommandSpec = SubcommandSpec {
    name: "tx",
    usage: "tx [--rebuild-initramfs] [-m <msg>] <cmd... | shell>",
    summary: "Execute a command or interactive shell inside a transaction",
    options: &[
        OptSpec {
            id: "rebuild-initramfs",
            short: None,
            long: Some("--rebuild-initramfs"),
            arg_name: None,
            description: "Rebuild initramfs after transaction completes",
            kind: OptKind::Flag,
        },
        OptSpec {
            id: "msg",
            short: Some("-m"),
            long: None,
            arg_name: Some("<msg>"),
            description: "Attach a description message to the transaction",
            kind: OptKind::Value,
        },
    ],
    stop_flags_at_positional: true,
};

const SPEC_ADD: SubcommandSpec = SubcommandSpec {
    name: "add",
    usage: "add <pkg...>",
    summary: "Install packages in a new transaction",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_PROMOTE: SubcommandSpec = SubcommandSpec {
    name: "promote",
    usage: "promote [-y|--yes]",
    summary: "Promote the pending transaction to be the default boot target",
    options: &[OptSpec {
        id: "yes",
        short: Some("-y"),
        long: Some("--yes"),
        arg_name: None,
        description: "Skip confirmation prompt",
        kind: OptKind::Flag,
    }],
    stop_flags_at_positional: false,
};

const SPEC_REBASE: SubcommandSpec = SubcommandSpec {
    name: "rebase",
    usage: "rebase [--profile <P>]",
    summary: "Rebase the system onto a spec profile",
    options: &[OptSpec {
        id: "profile",
        short: None,
        long: Some("--profile"),
        arg_name: Some("<P>"),
        description: "Target profile name",
        kind: OptKind::Value,
    }],
    stop_flags_at_positional: false,
};

const SPEC_AUDIT: SubcommandSpec = SubcommandSpec {
    name: "audit",
    usage: "audit",
    summary: "Audit system integrity and configuration",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_DOCTOR: SubcommandSpec = SubcommandSpec {
    name: "doctor",
    usage: "doctor [--scrub]",
    summary: "Diagnose and optionally scrub system state",
    options: &[OptSpec {
        id: "scrub",
        short: None,
        long: Some("--scrub"),
        arg_name: None,
        description: "Perform Btrfs scrub and cleanup checks",
        kind: OptKind::Flag,
    }],
    stop_flags_at_positional: false,
};

const SPEC_LIST: SubcommandSpec = SubcommandSpec {
    name: "list",
    usage: "list",
    summary: "List recorded transactions and snapshots",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_ROLLBACK: SubcommandSpec = SubcommandSpec {
    name: "rollback",
    usage: "rollback <id> [--snapshot-home]",
    summary: "Roll back to a previous transaction",
    options: &[OptSpec {
        id: "snapshot-home",
        short: None,
        long: Some("--snapshot-home"),
        arg_name: None,
        description: "Also snapshot /home before rolling back",
        kind: OptKind::Flag,
    }],
    stop_flags_at_positional: false,
};

const SPEC_GC: SubcommandSpec = SubcommandSpec {
    name: "gc",
    usage: "gc --keep <N>",
    summary: "Garbage-collect old unpinned transactions",
    options: &[OptSpec {
        id: "keep",
        short: None,
        long: Some("--keep"),
        arg_name: Some("<N>"),
        description: "Number of recent transactions to keep",
        kind: OptKind::Value,
    }],
    stop_flags_at_positional: false,
};

const SPEC_PIN: SubcommandSpec = SubcommandSpec {
    name: "pin",
    usage: "pin <id>",
    summary: "Pin a transaction to protect it from garbage collection",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_UNPIN: SubcommandSpec = SubcommandSpec {
    name: "unpin",
    usage: "unpin <id>",
    summary: "Unpin a previously pinned transaction",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_SNAPSHOT_HOME: SubcommandSpec = SubcommandSpec {
    name: "snapshot-home",
    usage: "snapshot-home [name]",
    summary: "Create a snapshot of /home",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_RESTORE_VOLATILE: SubcommandSpec = SubcommandSpec {
    name: "restore-volatile",
    usage: "restore-volatile [file | --list]",
    summary: "List or restore volatile state backups",
    options: &[OptSpec {
        id: "list",
        short: None,
        long: Some("--list"),
        arg_name: None,
        description: "List available volatile backups",
        kind: OptKind::Flag,
    }],
    stop_flags_at_positional: false,
};

const SPEC_REMOTE_INIT: SubcommandSpec = SubcommandSpec {
    name: "remote-init",
    usage: "remote-init <remote> <age_pubkey> <age_identity>",
    summary: "Initialize an encrypted remote sync target",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_PUSH: SubcommandSpec = SubcommandSpec {
    name: "push",
    usage: "push [id]",
    summary: "Push a transaction to the configured remote",
    options: &[],
    stop_flags_at_positional: false,
};

const SPEC_PULL: SubcommandSpec = SubcommandSpec {
    name: "pull",
    usage: "pull <id>",
    summary: "Pull a transaction from the configured remote",
    options: &[],
    stop_flags_at_positional: false,
};

const ALL_SPECS: &[&SubcommandSpec] = &[
    &SPEC_STATUS,
    &SPEC_TX,
    &SPEC_ADD,
    &SPEC_PROMOTE,
    &SPEC_REBASE,
    &SPEC_AUDIT,
    &SPEC_DOCTOR,
    &SPEC_LIST,
    &SPEC_ROLLBACK,
    &SPEC_GC,
    &SPEC_PIN,
    &SPEC_UNPIN,
    &SPEC_SNAPSHOT_HOME,
    &SPEC_RESTORE_VOLATILE,
    &SPEC_REMOTE_INIT,
    &SPEC_PUSH,
    &SPEC_PULL,
];

fn print_usage() {
    eprintln!("rasa - Transactional manager for Rasa OS\nUsage:");
    for spec in ALL_SPECS {
        eprintln!("  rasa {}", spec.usage);
    }
    eprintln!("\nRun 'rasa <subcommand> --help' for details on a specific subcommand.");
}

fn print_subcommand_help(spec: &SubcommandSpec) {
    eprintln!(
        "rasa {} - {}\n\nUsage:\n  rasa {}\n\nOptions:\n  -h, --help    Show this help message",
        spec.name, spec.summary, spec.usage
    );
    for opt in spec.options {
        let mut label = String::new();
        if let Some(s) = opt.short {
            label.push_str(s);
        }
        if let Some(l) = opt.long {
            if !label.is_empty() {
                label.push_str(", ");
            }
            label.push_str(l);
        }
        if let Some(arg) = opt.arg_name {
            label.push(' ');
            label.push_str(arg);
        }
        eprintln!("  {:<22} {}", label, opt.description);
    }
}

struct ParsedArgs {
    flags: Vec<&'static str>,
    values: Vec<(&'static str, String)>,
    positionals: Vec<String>,
}

impl ParsedArgs {
    fn has_flag(&self, id: &str) -> bool {
        self.flags.contains(&id)
    }

    fn get_value(&self, id: &str) -> Option<&str> {
        self.values
            .iter()
            .rev()
            .find(|(k, _)| *k == id)
            .map(|(_, v)| v.as_str())
    }

    fn require_value(&self, spec: &SubcommandSpec, id: &str, flag_label: &str) -> Result<&str> {
        self.get_value(id).ok_or_else(|| {
            RasaError::msg(format!(
                "Missing required option {} for {}\nUsage: rasa {}",
                flag_label, spec.name, spec.usage
            ))
        })
    }

    fn expect_no_positionals(&self, spec: &SubcommandSpec) -> Result<()> {
        if let Some(arg) = self.positionals.first() {
            bail!("Unexpected argument for {}: {}", spec.name, arg);
        }
        Ok(())
    }

    fn expect_one_positional(&self, spec: &SubcommandSpec, arg_label: &str) -> Result<&str> {
        match self.positionals.as_slice() {
            [single] => Ok(single.as_str()),
            [] => bail!(
                "Missing required argument {} for {}\nUsage: rasa {}",
                arg_label,
                spec.name,
                spec.usage
            ),
            [_, extra, ..] => bail!("Unexpected argument for {}: {}", spec.name, extra),
        }
    }

    fn expect_optional_positional(&self, spec: &SubcommandSpec) -> Result<Option<&str>> {
        match self.positionals.as_slice() {
            [] => Ok(None),
            [single] => Ok(Some(single.as_str())),
            [_, extra, ..] => bail!("Unexpected argument for {}: {}", spec.name, extra),
        }
    }

    fn expect_three_positionals(&self, spec: &SubcommandSpec) -> Result<(&str, &str, &str)> {
        match self.positionals.as_slice() {
            [a, b, c] => Ok((a.as_str(), b.as_str(), c.as_str())),
            [_, _, _, extra, ..] => bail!("Unexpected argument for {}: {}", spec.name, extra),
            _ => bail!(
                "Invalid number of arguments for {}\nUsage: rasa {}",
                spec.name,
                spec.usage
            ),
        }
    }
}

fn parse_args(spec: &SubcommandSpec, args: &[String]) -> Result<Option<ParsedArgs>> {
    let mut flags = Vec::new();
    let mut values = Vec::new();
    let mut positionals = Vec::new();

    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "-h" || arg == "--help" {
            print_subcommand_help(spec);
            return Ok(None);
        }
        if arg == "--" {
            positionals.extend(args[i + 1..].iter().cloned());
            break;
        }
        if let Some((flag, inline_val)) = arg
            .starts_with("--")
            .then(|| arg.split_once('='))
            .flatten()
            .map(|(f, v)| (f, Some(v)))
            .or_else(|| arg.starts_with("--").then_some((arg.as_str(), None)))
        {
            let opt = spec
                .options
                .iter()
                .find(|o| o.long == Some(flag))
                .ok_or_else(|| RasaError::msg(format!("Unknown flag for {}: {}", spec.name, flag)))?;
            match opt.kind {
                OptKind::Flag => {
                    if inline_val.is_some() {
                        bail!("Flag {} for {} does not take a value", flag, spec.name);
                    }
                    flags.push(opt.id);
                    i += 1;
                }
                OptKind::Value => {
                    let val = if let Some(v) = inline_val {
                        i += 1;
                        v.to_string()
                    } else {
                        i += 1;
                        if i >= args.len() {
                            bail!("Missing value for {} in {}", flag, spec.name);
                        }
                        let v = args[i].clone();
                        i += 1;
                        v
                    };
                    values.push((opt.id, val));
                }
            }
        } else if arg.starts_with('-') && arg != "-" {
            let opt = spec
                .options
                .iter()
                .find(|o| o.short == Some(arg.as_str()))
                .ok_or_else(|| RasaError::msg(format!("Unknown flag for {}: {}", spec.name, arg)))?;
            match opt.kind {
                OptKind::Flag => {
                    flags.push(opt.id);
                    i += 1;
                }
                OptKind::Value => {
                    i += 1;
                    if i >= args.len() {
                        bail!("Missing value for {} in {}", arg, spec.name);
                    }
                    values.push((opt.id, args[i].clone()));
                    i += 1;
                }
            }
        } else if spec.stop_flags_at_positional {
            positionals.extend(args[i..].iter().cloned());
            break;
        } else {
            positionals.push(arg.clone());
            i += 1;
        }
    }

    Ok(Some(ParsedArgs {
        flags,
        values,
        positionals,
    }))
}

fn find_spec(name: &str) -> Option<&'static SubcommandSpec> {
    ALL_SPECS.iter().copied().find(|s| s.name == name)
}

fn run() -> Result<()> {
    let args: Vec<String> = env::args().skip(1).collect();
    if args.is_empty() || args[0] == "-h" || args[0] == "--help" {
        print_usage();
        return Ok(());
    }
    if args[0] == "help" {
        match args.get(1) {
            None => {
                print_usage();
                return Ok(());
            }
            Some(sub) => {
                if let Some(spec) = find_spec(sub) {
                    if args.len() > 2 {
                        bail!("Unexpected argument for help: {}", args[2]);
                    }
                    print_subcommand_help(spec);
                    return Ok(());
                }
                print_usage();
                bail!("Unknown subcommand: {}", sub);
            }
        }
    }

    if args[0] == "--version" || args[0] == "-V" {
        println!("rasa {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }

    if unsafe { libc::geteuid() } != 0 {
        bail!("rasa must be run as root (euid=0)");
    }

    let subcmd = args[0].as_str();
    let rest = &args[1..];
    let cmdline = parse_cmdline();

    match subcmd {
        "status" => {
            let Some(parsed) = parse_args(&SPEC_STATUS, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_STATUS)?;
            let ctx = RasaContext::enter_readonly(&cmdline, false)?;
            audit::cmd_status(&ctx.cfg, &cmdline)
        }
        "audit" => {
            let Some(parsed) = parse_args(&SPEC_AUDIT, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_AUDIT)?;
            let ctx = RasaContext::enter_readonly(&cmdline, false)?;
            audit::cmd_audit(&ctx.cfg)
        }
        "doctor" => {
            let Some(parsed) = parse_args(&SPEC_DOCTOR, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_DOCTOR)?;
            let scrub = parsed.has_flag("scrub");
            let ctx = RasaContext::enter_readonly(&cmdline, false)?;
            audit::cmd_doctor(&ctx.cfg, scrub)
        }
        "list" => {
            let Some(parsed) = parse_args(&SPEC_LIST, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_LIST)?;
            let ctx = RasaContext::enter_readonly(&cmdline, true)?;
            history::cmd_list(&ctx, &cmdline)
        }
        "tx" => {
            let Some(parsed) = parse_args(&SPEC_TX, rest)? else {
                return Ok(());
            };
            if parsed.positionals.is_empty() {
                bail!(
                    "Missing command for tx\nUsage: rasa {}",
                    SPEC_TX.usage
                );
            }
            let rebuild = parsed.has_flag("rebuild-initramfs");
            let msg = parsed.get_value("msg").map(str::to_string);
            let ctx = RasaContext::enter(&cmdline, true)?;
            tx::cmd_tx(&ctx, &parsed.positionals, msg, rebuild)
        }
        "add" => {
            let Some(parsed) = parse_args(&SPEC_ADD, rest)? else {
                return Ok(());
            };
            if parsed.positionals.is_empty() {
                bail!(
                    "Missing package name(s) for add\nUsage: rasa {}",
                    SPEC_ADD.usage
                );
            }
            let ctx = RasaContext::enter(&cmdline, true)?;
            tx::cmd_add(&ctx, &parsed.positionals)
        }
        "promote" => {
            let Some(parsed) = parse_args(&SPEC_PROMOTE, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_PROMOTE)?;
            let auto_yes = parsed.has_flag("yes");
            let ctx = RasaContext::enter(&cmdline, true)?;
            promote::cmd_promote(&ctx, auto_yes)
        }
        "rebase" => {
            let Some(parsed) = parse_args(&SPEC_REBASE, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_REBASE)?;
            let profile = parsed.get_value("profile");
            let ctx = RasaContext::enter(&cmdline, true)?;
            rebase::cmd_rebase(&ctx, profile)
        }
        "rollback" => {
            let Some(parsed) = parse_args(&SPEC_ROLLBACK, rest)? else {
                return Ok(());
            };
            let id = parsed.expect_one_positional(&SPEC_ROLLBACK, "<id>")?;
            let snap = parsed.has_flag("snapshot-home");
            let ctx = RasaContext::enter(&cmdline, true)?;
            history::cmd_rollback(&ctx, id, snap)
        }
        "gc" => {
            let Some(parsed) = parse_args(&SPEC_GC, rest)? else {
                return Ok(());
            };
            parsed.expect_no_positionals(&SPEC_GC)?;
            let raw_keep = parsed.require_value(&SPEC_GC, "keep", "--keep")?;
            let keep_n = raw_keep
                .parse::<usize>()
                .map_err(|_| RasaError::msg(format!("Invalid value for --keep in gc: {}", raw_keep)))?;
            let ctx = RasaContext::enter(&cmdline, true)?;
            history::cmd_gc(&ctx, &cmdline, keep_n)
        }
        "pin" => {
            let Some(parsed) = parse_args(&SPEC_PIN, rest)? else {
                return Ok(());
            };
            let id = parsed.expect_one_positional(&SPEC_PIN, "<id>")?;
            let ctx = RasaContext::enter(&cmdline, false)?;
            history::cmd_pin(&ctx.cfg, id, true)
        }
        "unpin" => {
            let Some(parsed) = parse_args(&SPEC_UNPIN, rest)? else {
                return Ok(());
            };
            let id = parsed.expect_one_positional(&SPEC_UNPIN, "<id>")?;
            let ctx = RasaContext::enter(&cmdline, false)?;
            history::cmd_pin(&ctx.cfg, id, false)
        }
        "snapshot-home" => {
            let Some(parsed) = parse_args(&SPEC_SNAPSHOT_HOME, rest)? else {
                return Ok(());
            };
            let label = parsed.expect_optional_positional(&SPEC_SNAPSHOT_HOME)?;
            let ctx = RasaContext::enter(&cmdline, false)?;
            history::cmd_snapshot_home(&ctx.cfg, label)
        }
        "restore-volatile" => {
            let Some(parsed) = parse_args(&SPEC_RESTORE_VOLATILE, rest)? else {
                return Ok(());
            };
            let file = parsed.expect_optional_positional(&SPEC_RESTORE_VOLATILE)?;
            let list = parsed.has_flag("list");
            if list && file.is_some() {
                bail!("Cannot specify both --list and a file for restore-volatile");
            }
            let list_only = list || file.is_none();
            let ctx = RasaContext::enter(&cmdline, false)?;
            history::cmd_restore_volatile(&ctx.cfg, file, list_only)
        }
        "remote-init" => {
            let Some(parsed) = parse_args(&SPEC_REMOTE_INIT, rest)? else {
                return Ok(());
            };
            let (remote, pubkey, identity) = parsed.expect_three_positionals(&SPEC_REMOTE_INIT)?;
            let ctx = RasaContext::enter(&cmdline, false)?;
            sync::cmd_remote_init(&ctx.cfg, remote, pubkey, identity)
        }
        "push" => {
            let Some(parsed) = parse_args(&SPEC_PUSH, rest)? else {
                return Ok(());
            };
            let target = parsed.expect_optional_positional(&SPEC_PUSH)?;
            let ctx = RasaContext::enter(&cmdline, false)?;
            sync::cmd_push(&ctx.cfg, target)
        }
        "pull" => {
            let Some(parsed) = parse_args(&SPEC_PULL, rest)? else {
                return Ok(());
            };
            let id = parsed.expect_one_positional(&SPEC_PULL, "<id>")?;
            let ctx = RasaContext::enter(&cmdline, true)?;
            sync::cmd_pull(&ctx, id)
        }
        other => {
            print_usage();
            bail!("Unknown subcommand: {}", other);
        }
    }
}

fn main() {
    if let Err(e) = run() {
        eprintln!("[rasa ERROR] {}", e);
        process::exit(1);
    }
}
