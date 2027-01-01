//! `davy oidc`: whether people sign in to the web UI through an OpenID
//! Connect provider. The setting lives in the data directory, and the
//! server reads it at start.

use super::config::{self, Claim, Config, Role};
use crate::{access::Level, install};
use clap::{Args, Subcommand, ValueEnum};
use std::{io::Write, path::Path, path::PathBuf};

#[derive(Subcommand)]
pub enum Oidc {
    /// Signs people in through a provider. States the whole setting; a
    /// restart of `davy serve` applies it.
    Set(Set),
    /// Prints the setting and the redirect and logout URIs to register.
    Show {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Removes the setting, so people sign in with passwords again after a
    /// restart.
    Off {
        #[arg(long)]
        data: PathBuf,
        #[arg(long)]
        json: bool,
    },
}

#[derive(Args)]
pub struct Set {
    /// The issuer, exactly as the provider's tokens name it.
    #[arg(long)]
    issuer: String,
    /// The client id the provider gave Davy.
    #[arg(long)]
    client_id: String,
    /// The name on the button, "Sign in with LABEL".
    #[arg(long, default_value = "SSO")]
    label: String,
    /// Only e-mails of this domain sign in. Repeat for more.
    #[arg(long = "domain", value_name = "DOMAIN")]
    domains: Vec<String>,
    /// An allowed e-mail without a user gets one. Needs --domain.
    #[arg(long)]
    new_people: bool,
    /// Whether people may still sign in with a password.
    #[arg(long, value_enum, default_value_t = OnOff::On)]
    passwords: OnOff,
    /// A claim every token must carry, such as hd=example.com.
    #[arg(long, value_name = "NAME=VALUE")]
    require_claim: Option<String>,
    /// A role of the ID token's `roles` and the level it gives: read,
    /// triage or full. Repeat for more. Needs --passwords off.
    #[arg(long = "role", value_name = "NAME=LEVEL")]
    roles: Vec<String>,
    /// A scope to ask for after `openid email`, for a provider that sends
    /// a claim only for its scope. Repeat for more.
    #[arg(long = "scope", value_name = "NAME")]
    scopes: Vec<String>,
    #[arg(long)]
    data: PathBuf,
    #[arg(long)]
    json: bool,
}

#[derive(Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OnOff {
    On,
    Off,
}

pub fn run(out: &mut impl Write, command: Oidc) -> anyhow::Result<()> {
    match command {
        Oidc::Set(args) => set(out, args),
        Oidc::Show { data, json } => {
            let config = Config::load(&data)?;
            print(out, &data, config.as_ref(), json, false, None)
        }
        Oidc::Off { data, json } => {
            match std::fs::remove_file(data.join(config::FILE)) {
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
            print(out, &data, None, json, true, None)
        }
    }
}

fn set(out: &mut impl Write, args: Set) -> anyhow::Result<()> {
    anyhow::ensure!(
        args.data.is_dir(),
        "{} is no directory, run `davy setup` first",
        args.data.display()
    );
    let require_claim = match &args.require_claim {
        Some(pair) => {
            let (name, value) = pair
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--require-claim is NAME=VALUE"))?;
            Some(Claim {
                name: name.to_owned(),
                value: value.to_owned(),
            })
        }
        None => None,
    };
    let roles = args
        .roles
        .iter()
        .map(|pair| {
            let (name, level) = pair
                .split_once('=')
                .ok_or_else(|| anyhow::anyhow!("--role is NAME=LEVEL"))?;
            Ok(Role {
                name: name.to_owned(),
                level: Level::parse(level).map_err(anyhow::Error::msg)?,
            })
        })
        .collect::<anyhow::Result<_>>()?;
    let config = Config {
        issuer: args.issuer,
        client_id: args.client_id,
        label: args.label,
        domains: args
            .domains
            .iter()
            .map(|d| d.trim().to_lowercase())
            .collect(),
        new_people: args.new_people,
        passwords: args.passwords == OnOff::On,
        require_claim,
        roles,
        scopes: args.scopes,
    };
    config.check().map_err(anyhow::Error::msg)?;
    anyhow::ensure!(!config.any_google_account(), config::ANY_GOOGLE_ACCOUNT);
    // A setting before that does not load kept the server from starting,
    // so no session ran under its mapping.
    let mapped_before = Config::load(&args.data)
        .ok()
        .flatten()
        .is_some_and(|c| !c.roles.is_empty());
    let note = (mapped_before && config.roles.is_empty()).then_some(DROPPED);
    let text = serde_json::to_string_pretty(&config)? + "\n";
    install::setup::write(&args.data.join(config::FILE), &text)?;
    print(out, &args.data, Some(&config), args.json, true, note)
}

/// The warning of a `set` without `--role` over a setting with a mapping.
const DROPPED: &str =
    "the setting before mapped roles and this one maps none: after a restart every person is full";

fn print(
    out: &mut impl Write,
    data: &Path,
    config: Option<&Config>,
    json: bool,
    changed: bool,
    note: Option<&str>,
) -> anyhow::Result<()> {
    let public_url = install::Settings::load(data)
        .and_then(|s| s.public_url())
        .ok();
    let redirect = public_url.as_ref().map(config::redirect_uri);
    let logout = public_url.as_ref().map(config::logout_uri);
    if json {
        let mut v = serde_json::json!({
            "oidc": config,
            "redirect_uri": redirect,
            "logout_uri": logout,
            "restart": changed
        });
        if let Some(note) = note {
            v["note"] = note.into();
        }
        writeln!(out, "{v}")?;
        return Ok(());
    }
    match config {
        None => writeln!(out, "people sign in with passwords")?,
        Some(c) => {
            writeln!(
                out,
                "issuer\t{}\nclient id\t{}\nlabel\t{}",
                c.issuer, c.client_id, c.label
            )?;
            let domains = if c.domains.is_empty() {
                "any".to_owned()
            } else {
                c.domains.join(" ")
            };
            writeln!(out, "domains\t{domains}\nnew people\t{}", c.new_people)?;
            writeln!(out, "passwords\t{}", if c.passwords { "on" } else { "off" })?;
            if let Some(claim) = &c.require_claim {
                writeln!(out, "required claim\t{}={}", claim.name, claim.value)?;
            }
            for role in &c.roles {
                writeln!(out, "role\t{}={}", role.name, role.level.as_str())?;
            }
            if !c.scopes.is_empty() {
                writeln!(out, "scope\t{}", c.scope())?;
            }
            match &redirect {
                Some(r) => writeln!(out, "redirect URI\t{r}")?,
                None => writeln!(out, "redirect URI\tPUBLIC_URL/{}", config::CALLBACK)?,
            }
            match &logout {
                Some(l) => writeln!(out, "logout URI\t{l}")?,
                None => writeln!(out, "logout URI\tPUBLIC_URL/{}", config::LOGOUT)?,
            }
        }
    }
    if changed {
        writeln!(out, "restart davy serve to apply")?;
    }
    if let Some(note) = note {
        writeln!(out, "{note}")?;
    }
    Ok(())
}

#[cfg(test)]
#[path = "cli_tests.rs"]
mod tests;
