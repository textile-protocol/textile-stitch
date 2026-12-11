// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (c) 2026 Textile, Inc.
//! Command-line parsing for the bot. Kept as a pure function over an argument
//! iterator so it's unit-testable without touching the real process args.

use anyhow::anyhow;

/// What the operator asked the binary to do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Command {
    /// Run the bot against a config file.
    Run { config: String, dry_run: bool },
    /// Approve the config's input tokens to Permit2 and exit. `exact` approves
    /// only fixed configured liquidity instead of an unlimited allowance.
    Approve {
        config: String,
        dry_run: bool,
        exact: bool,
    },
    /// Print the version and exit.
    Version,
    /// Self-update to the latest release and exit.
    Update,
    /// Print usage and exit.
    Help,
    /// Interactively create a config in `dir` (or the default dir if None).
    Init { dir: Option<String> },
    /// Register this bot's wallet with Textile and write `[rfq]` +
    /// `rfq-api.key`. `venue_url` overrides the enroll endpoint (tests, and
    /// operators pointed at a private venue).
    Connect {
        config: String,
        venue_url: Option<String>,
    },
    /// Move tokens out of the bot's wallet: `token` is an ERC-20 address or
    /// `native` for the gas coin, `amount` a human decimal or `all`, `to` the
    /// destination. Signs with the bot's own signer and exits.
    Withdraw {
        config: String,
        token: String,
        amount: String,
        to: String,
    },
    /// Read the Permit2 allowances of a custody wallet, or with `token` and
    /// `cap` ask the custodian to set one to exactly `cap` whole tokens.
    /// `dry_run` plans without sending; `yes` skips the confirmation.
    Allowance {
        config: String,
        token: Option<String>,
        cap: Option<String>,
        dry_run: bool,
        yes: bool,
    },
    /// Mint this bot's ERC-8004 agent identity on its chain's Identity
    /// Registry, or with `agent_id` link one the wallet already owns, and
    /// record the id under `[erc8004]`. `name` and `description` replace the
    /// generated text that goes onchain. `dry_run` prints the file and the
    /// cost without sending. `record` off prints the id instead of writing
    /// it: the panel mounts the config read-only and records it itself.
    Register {
        config: String,
        name: Option<String>,
        description: Option<String>,
        agent_id: Option<u64>,
        dry_run: bool,
        record: bool,
    },
}

/// Parse a command from an argument iterator (already skipping argv[0]).
///
/// `--version`, `--update`, and `--help` are terminal: they short-circuit and
/// never require a config. Otherwise the binary runs, which needs `--config`.
pub fn parse<I: IntoIterator<Item = String>>(args: I) -> anyhow::Result<Command> {
    let mut config: Option<String> = None;
    let mut dry_run = false;
    let mut approve = false;
    let mut exact = false;
    let mut init = false;
    let mut connect = false;
    let mut venue_url: Option<String> = None;
    let mut dir: Option<String> = None;
    let mut withdraw = false;
    let mut token: Option<String> = None;
    let mut amount: Option<String> = None;
    let mut to: Option<String> = None;
    let mut register = false;
    let mut name: Option<String> = None;
    let mut description: Option<String> = None;
    let mut agent_id: Option<u64> = None;
    let mut no_record = false;
    let mut allowance = false;
    let mut cap: Option<String> = None;
    let mut yes = false;
    let mut it = args.into_iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--version" | "-V" => return Ok(Command::Version),
            "--update" => return Ok(Command::Update),
            "--help" | "-h" => return Ok(Command::Help),
            // Verb: `stitch approve --config <path> [--exact] [--dry-run]`.
            "approve" => approve = true,
            "--config" => config = Some(it.next().ok_or_else(|| anyhow!("--config needs a path"))?),
            "--dry-run" => dry_run = true,
            "--exact" => exact = true,
            "init" => init = true,
            // Verb: `stitch connect --config <path> [--venue <url>]`.
            "connect" => connect = true,
            "--venue" => venue_url = Some(it.next().ok_or_else(|| anyhow!("--venue needs a URL"))?),
            "--dir" => dir = Some(it.next().ok_or_else(|| anyhow!("--dir needs a path"))?),
            // Verb: `stitch withdraw --config <path> --token <addr|native> --amount <n|all> --to <addr>`.
            "withdraw" => withdraw = true,
            "--token" => {
                token = Some(
                    it.next()
                        .ok_or_else(|| anyhow!("--token needs an address or `native`"))?,
                )
            }
            "--amount" => {
                amount = Some(
                    it.next()
                        .ok_or_else(|| anyhow!("--amount needs a number or `all`"))?,
                )
            }
            "--to" => to = Some(it.next().ok_or_else(|| anyhow!("--to needs an address"))?),
            // Verb: `stitch allowance --config <path> [--token <address|symbol> --cap <amount>]
            // [--dry-run] [--yes]`.
            "allowance" => allowance = true,
            "--cap" => {
                cap = Some(
                    it.next()
                        .ok_or_else(|| anyhow!("--cap needs an amount of tokens"))?,
                )
            }
            "--yes" => yes = true,
            // Verb: `stitch register --config <path> [--name <text>] [--description <text>]
            // [--agent-id <id>] [--dry-run]`.
            "register" => register = true,
            "--name" => name = Some(it.next().ok_or_else(|| anyhow!("--name needs text"))?),
            "--description" => {
                description = Some(
                    it.next()
                        .ok_or_else(|| anyhow!("--description needs text"))?,
                )
            }
            "--no-record" => no_record = true,
            "--agent-id" => {
                let raw = it
                    .next()
                    .ok_or_else(|| anyhow!("--agent-id needs a token id"))?;
                agent_id = Some(
                    raw.trim()
                        .parse()
                        .map_err(|_| anyhow!("--agent-id {raw:?} is not a token id"))?,
                );
            }
            other => return Err(anyhow!("unknown argument: {other}")),
        }
    }
    // Verbs are mutually exclusive, and so are their flags. Both used to be
    // resolved by an if-chain in priority order, which meant a malformed
    // invocation silently ran the higher-priority one and dropped the rest:
    // `stitch approve connect --config x --exact` enrolled — issuing a
    // credential and rewriting the config — while ignoring both the approval
    // and a flag documented as approve-only. Validate the whole invocation
    // before dispatching, so a wrong command line is an error rather than the
    // wrong live operation.
    let verbs: Vec<&str> = [
        (init, "init"),
        (connect, "connect"),
        (approve, "approve"),
        (withdraw, "withdraw"),
        (allowance, "allowance"),
        (register, "register"),
    ]
    .into_iter()
    .filter_map(|(on, name)| on.then_some(name))
    .collect();
    if verbs.len() > 1 {
        return Err(anyhow!("pick one verb, got `{}`", verbs.join("` and `")));
    }
    if dir.is_some() && !init {
        return Err(anyhow!("--dir only applies to `init`"));
    }
    if venue_url.is_some() && !connect {
        return Err(anyhow!("--venue only applies to `connect`"));
    }
    if exact && !approve {
        return Err(anyhow!("--exact only applies to `approve`"));
    }
    if (amount.is_some() || to.is_some()) && !withdraw {
        return Err(anyhow!("--amount and --to only apply to `withdraw`"));
    }
    if token.is_some() && !(withdraw || allowance) {
        return Err(anyhow!(
            "--token only applies to `withdraw` and `allowance`"
        ));
    }
    if (cap.is_some() || yes) && !allowance {
        return Err(anyhow!("--cap and --yes only apply to `allowance`"));
    }
    if allowance && token.is_some() != cap.is_some() {
        // Half a request is a typo, and guessing the other half would send
        // something nobody asked for.
        return Err(anyhow!(
            "`allowance` takes --token and --cap together to set one, or neither to read them"
        ));
    }
    if allowance && cap.is_none() && (dry_run || yes) {
        return Err(anyhow!(
            "--dry-run and --yes only apply when `allowance` sets one (--token and --cap)"
        ));
    }
    if (name.is_some() || description.is_some() || agent_id.is_some() || no_record) && !register {
        return Err(anyhow!(
            "--name, --description, --agent-id and --no-record only apply to `register`"
        ));
    }
    if agent_id.is_some() && (name.is_some() || description.is_some()) {
        // Linking sends nothing, so there is nowhere for new text to go.
        return Err(anyhow!(
            "--agent-id links an identity the wallet already owns; --name and --description \
             only apply when registering a new one"
        ));
    }
    if dry_run && withdraw {
        return Err(anyhow!("--dry-run does not apply to `withdraw`"));
    }
    if dry_run && connect {
        // `--dry-run` means "read, don't write", and enrollment has no such
        // shape: the venue round trip *is* the operation.
        return Err(anyhow!(
            "--dry-run does not apply to `connect`: enrolling issues a maker credential and \
             rewrites the config, so there is nothing to simulate"
        ));
    }
    if dry_run && init {
        return Err(anyhow!("--dry-run does not apply to `init`"));
    }

    if init {
        return Ok(Command::Init { dir });
    }
    let config = config.ok_or_else(|| anyhow!("--config <path> is required"))?;
    if connect {
        return Ok(Command::Connect { config, venue_url });
    }
    if approve {
        return Ok(Command::Approve {
            config,
            dry_run,
            exact,
        });
    }
    if withdraw {
        return Ok(Command::Withdraw {
            config,
            token: token.ok_or_else(|| anyhow!("withdraw needs --token <address|native>"))?,
            amount: amount.ok_or_else(|| anyhow!("withdraw needs --amount <number|all>"))?,
            to: to.ok_or_else(|| anyhow!("withdraw needs --to <address>"))?,
        });
    }
    if allowance {
        return Ok(Command::Allowance {
            config,
            token,
            cap,
            dry_run,
            yes,
        });
    }
    if register {
        return Ok(Command::Register {
            config,
            name,
            description,
            agent_id,
            dry_run,
            record: !no_record,
        });
    }
    Ok(Command::Run { config, dry_run })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_vec(args: &[&str]) -> anyhow::Result<Command> {
        parse(args.iter().map(|s| s.to_string()))
    }

    #[test]
    fn a_malformed_invocation_never_picks_a_verb_for_you() {
        // These used to resolve by if-chain priority, so the extra verb and the
        // approve-only flag were dropped and Connect ran — issuing a credential
        // and rewriting the config off a command line that asked for neither.
        let err = parse_vec(&["approve", "connect", "--config", "s.toml", "--exact"])
            .expect_err("two verbs must not silently resolve to one");
        assert!(err.to_string().contains("connect"), "{err}");
        assert!(err.to_string().contains("approve"), "{err}");

        // Flags belong to their verb, whichever verb won before.
        for (args, want) in [
            (vec!["connect", "--config", "s.toml", "--exact"], "--exact"),
            (
                vec!["approve", "--config", "s.toml", "--venue", "http://x"],
                "--venue",
            ),
            (vec!["init", "--dir", "d", "--exact"], "--exact"),
            (vec!["--config", "s.toml", "--dir", "d"], "--dir"),
            (vec!["init", "--dry-run"], "--dry-run"),
        ] {
            let err = parse_vec(&args).expect_err(&format!("{args:?} must be rejected"));
            assert!(err.to_string().contains(want), "{args:?}: {err}");
        }

        // The valid shapes still parse.
        assert_eq!(
            parse_vec(&["approve", "--config", "s.toml", "--exact", "--dry-run"]).unwrap(),
            Command::Approve {
                config: "s.toml".into(),
                dry_run: true,
                exact: true
            }
        );
        assert_eq!(
            parse_vec(&["init", "--dir", "d"]).unwrap(),
            Command::Init {
                dir: Some("d".into())
            }
        );
    }

    #[test]
    fn withdraw_needs_all_three_and_nothing_else_takes_them() {
        assert_eq!(
            parse_vec(&[
                "withdraw",
                "--config",
                "s.toml",
                "--token",
                "native",
                "--amount",
                "all",
                "--to",
                "0x000000000000000000000000000000000000dEaD"
            ])
            .unwrap(),
            Command::Withdraw {
                config: "s.toml".into(),
                token: "native".into(),
                amount: "all".into(),
                to: "0x000000000000000000000000000000000000dEaD".into(),
            }
        );
        for (args, want) in [
            (
                vec![
                    "withdraw", "--config", "s.toml", "--token", "native", "--to", "0x1",
                ],
                "--amount",
            ),
            (
                vec![
                    "withdraw", "--config", "s.toml", "--amount", "1", "--to", "0x1",
                ],
                "--token",
            ),
            (
                vec![
                    "withdraw", "--config", "s.toml", "--token", "native", "--amount", "1",
                ],
                "--to",
            ),
            (
                vec!["approve", "--config", "s.toml", "--to", "0x1"],
                "only apply to `withdraw`",
            ),
            (
                vec![
                    "withdraw",
                    "--config",
                    "s.toml",
                    "--token",
                    "native",
                    "--amount",
                    "1",
                    "--to",
                    "0x1",
                    "--dry-run",
                ],
                "does not apply",
            ),
        ] {
            let err = parse_vec(&args).expect_err(&format!("{args:?} must be rejected"));
            assert!(err.to_string().contains(want), "{args:?}: {err}");
        }
    }

    #[test]
    fn allowance_reads_without_a_cap_and_sets_with_token_and_cap_together() {
        assert_eq!(
            parse_vec(&["allowance", "--config", "s.toml"]).unwrap(),
            Command::Allowance {
                config: "s.toml".into(),
                token: None,
                cap: None,
                dry_run: false,
                yes: false,
            }
        );
        assert_eq!(
            parse_vec(&[
                "allowance",
                "--config",
                "s.toml",
                "--token",
                "USDT",
                "--cap",
                "10000",
                "--dry-run",
            ])
            .unwrap(),
            Command::Allowance {
                config: "s.toml".into(),
                token: Some("USDT".into()),
                cap: Some("10000".into()),
                dry_run: true,
                yes: false,
            }
        );
        for (args, want) in [
            // Half a request is refused rather than guessed.
            (
                vec!["allowance", "--config", "s.toml", "--cap", "10"],
                "together",
            ),
            (
                vec!["allowance", "--config", "s.toml", "--token", "USDT"],
                "together",
            ),
            // Nothing to confirm or simulate when only reading.
            (
                vec!["allowance", "--config", "s.toml", "--yes"],
                "only apply when",
            ),
            (
                vec!["allowance", "--config", "s.toml", "--dry-run"],
                "only apply when",
            ),
            // Its flags stay its own.
            (
                vec!["approve", "--config", "s.toml", "--cap", "10"],
                "only apply to `allowance`",
            ),
            (
                vec!["approve", "--config", "s.toml", "--token", "USDT"],
                "--token only applies",
            ),
            (
                vec!["allowance", "--config", "s.toml", "--to", "0x1"],
                "only apply to `withdraw`",
            ),
            (
                vec!["allowance", "approve", "--config", "s.toml"],
                "pick one verb",
            ),
        ] {
            let err = parse_vec(&args).expect_err(&format!("{args:?} must be rejected"));
            assert!(err.to_string().contains(want), "{args:?}: {err}");
        }
    }

    #[test]
    fn connect_refuses_dry_run() {
        // Enrollment issues a credential and rewrites the config on the venue's
        // say-so. Accepting `--dry-run` and doing it anyway is the one outcome
        // an operator who typed that flag did not ask for.
        let err = parse_vec(&["connect", "--config", "stitch.toml", "--dry-run"])
            .expect_err("connect must refuse --dry-run");
        assert!(err.to_string().contains("--dry-run"), "{err}");
        assert!(err.to_string().contains("connect"), "{err}");
        // Without it, connect still parses.
        assert_eq!(
            parse_vec(&["connect", "--config", "stitch.toml"]).unwrap(),
            Command::Connect {
                config: "stitch.toml".into(),
                venue_url: None
            }
        );
    }

    #[test]
    fn config_only_runs_without_dry_run() {
        let cmd = parse_vec(&["--config", "stitch.toml"]).unwrap();
        assert_eq!(
            cmd,
            Command::Run {
                config: "stitch.toml".into(),
                dry_run: false
            }
        );
    }

    #[test]
    fn dry_run_flag_sets_dry_run() {
        let cmd = parse_vec(&["--config", "stitch.toml", "--dry-run"]).unwrap();
        assert_eq!(
            cmd,
            Command::Run {
                config: "stitch.toml".into(),
                dry_run: true
            }
        );
    }

    #[test]
    fn version_flag_short_circuits() {
        assert_eq!(parse_vec(&["--version"]).unwrap(), Command::Version);
        assert_eq!(parse_vec(&["-V"]).unwrap(), Command::Version);
    }

    #[test]
    fn version_wins_over_other_args() {
        // Asking for the version should never require a config.
        assert_eq!(
            parse_vec(&["--config", "x.toml", "--version"]).unwrap(),
            Command::Version
        );
    }

    #[test]
    fn update_flag_is_recognized() {
        assert_eq!(parse_vec(&["--update"]).unwrap(), Command::Update);
    }

    #[test]
    fn help_flag_is_recognized() {
        assert_eq!(parse_vec(&["--help"]).unwrap(), Command::Help);
        assert_eq!(parse_vec(&["-h"]).unwrap(), Command::Help);
    }

    #[test]
    fn approve_verb_defaults_to_max() {
        let cmd = parse_vec(&["approve", "--config", "stitch.toml"]).unwrap();
        assert_eq!(
            cmd,
            Command::Approve {
                config: "stitch.toml".into(),
                dry_run: false,
                exact: false,
            }
        );
    }

    #[test]
    fn approve_verb_accepts_exact_and_dry_run() {
        let cmd =
            parse_vec(&["approve", "--config", "stitch.toml", "--exact", "--dry-run"]).unwrap();
        assert_eq!(
            cmd,
            Command::Approve {
                config: "stitch.toml".into(),
                dry_run: true,
                exact: true,
            }
        );
    }

    #[test]
    fn approve_still_needs_a_config() {
        assert!(parse_vec(&["approve"]).is_err());
    }

    #[test]
    fn exact_without_approve_is_an_error() {
        assert!(parse_vec(&["--config", "stitch.toml", "--exact"]).is_err());
    }

    #[test]
    fn missing_config_is_an_error() {
        assert!(parse_vec(&["--dry-run"]).is_err());
    }

    #[test]
    fn unknown_arg_is_an_error() {
        assert!(parse_vec(&["--config", "x.toml", "--frobnicate"]).is_err());
    }

    #[test]
    fn config_without_value_is_an_error() {
        assert!(parse_vec(&["--config"]).is_err());
    }

    #[test]
    fn init_verb_without_dir() {
        assert_eq!(parse_vec(&["init"]).unwrap(), Command::Init { dir: None });
    }

    #[test]
    fn init_verb_with_dir() {
        assert_eq!(
            parse_vec(&["init", "--dir", "/opt/stitch"]).unwrap(),
            Command::Init {
                dir: Some("/opt/stitch".into())
            }
        );
    }

    #[test]
    fn init_does_not_require_config() {
        assert!(parse_vec(&["init"]).is_ok());
    }

    #[test]
    fn connect_verb_needs_a_config() {
        assert!(parse_vec(&["connect"]).is_err());
        assert_eq!(
            parse_vec(&["connect", "--config", "stitch.toml"]).unwrap(),
            Command::Connect {
                config: "stitch.toml".into(),
                venue_url: None,
            }
        );
    }

    #[test]
    fn connect_verb_accepts_a_venue_override() {
        assert_eq!(
            parse_vec(&[
                "connect",
                "--config",
                "stitch.toml",
                "--venue",
                "https://api.example/v2/maker/enroll",
            ])
            .unwrap(),
            Command::Connect {
                config: "stitch.toml".into(),
                venue_url: Some("https://api.example/v2/maker/enroll".into()),
            }
        );
    }

    #[test]
    fn venue_without_connect_is_an_error() {
        assert!(parse_vec(&["--config", "x.toml", "--venue", "https://x"]).is_err());
    }

    #[test]
    fn venue_without_value_is_an_error() {
        assert!(parse_vec(&["connect", "--config", "x.toml", "--venue"]).is_err());
    }

    #[test]
    fn register_takes_its_text_and_a_dry_run() {
        assert_eq!(
            parse_vec(&[
                "register",
                "--config",
                "s.toml",
                "--name",
                "Acme MM · cNGN/USDT",
                "--description",
                "Quotes cNGN",
                "--dry-run",
                "--no-record",
            ])
            .unwrap(),
            Command::Register {
                config: "s.toml".into(),
                name: Some("Acme MM · cNGN/USDT".into()),
                description: Some("Quotes cNGN".into()),
                agent_id: None,
                dry_run: true,
                record: false,
            }
        );
        assert_eq!(
            parse_vec(&["register", "--config", "s.toml", "--agent-id", "0"]).unwrap(),
            Command::Register {
                config: "s.toml".into(),
                name: None,
                description: None,
                agent_id: Some(0),
                dry_run: false,
                record: true,
            }
        );
    }

    #[test]
    fn register_flags_stay_with_register() {
        for (args, want) in [
            (
                vec!["approve", "--config", "s.toml", "--name", "x"],
                "only apply to `register`",
            ),
            (
                vec!["--config", "s.toml", "--agent-id", "3"],
                "only apply to `register`",
            ),
            (
                vec!["withdraw", "--config", "s.toml", "--no-record"],
                "only apply to `register`",
            ),
            (
                vec![
                    "register",
                    "--config",
                    "s.toml",
                    "--agent-id",
                    "3",
                    "--name",
                    "x",
                ],
                "--agent-id links",
            ),
            (
                vec!["register", "--config", "s.toml", "--agent-id", "-1"],
                "not a token id",
            ),
            (
                vec!["register", "withdraw", "--config", "s.toml"],
                "pick one verb",
            ),
        ] {
            let err = parse_vec(&args).expect_err(&format!("{args:?} must be rejected"));
            assert!(err.to_string().contains(want), "{args:?}: {err}");
        }
    }
}
