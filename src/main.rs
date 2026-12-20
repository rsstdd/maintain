mod cli;
mod config;
mod health;
mod inventory;
mod locate;
mod managers;
mod notify;
mod platform;
mod resources;
mod run;
mod runner;
mod schedule;
mod state;
mod sudoers;
mod sys;
mod windows;

use std::process::ExitCode;

use clap::Parser;
use env_logger::Env;
use log::error;

use cli::{Cli, Cmd, ScheduleCmd, SudoersCmd};
use run::Context;

fn main() -> ExitCode {
    let cli = Cli::parse();
    env_logger::init_from_env(
        Env::default()
            .filter_or("MY_LOG_LEVEL", "info")
            .write_style_or("MY_LOG_STYLE", "auto"),
    );

    match dispatch(&cli) {
        Ok(code) => ExitCode::from(code),
        Err(msg) => {
            error!("{msg}");
            ExitCode::from(2)
        }
    }
}

fn dispatch(cli: &Cli) -> Result<u8, String> {
    let ctx = || Context::load(cli.config.as_deref());
    match &cli.command {
        None => run::run(&ctx()?, &cli.run),
        Some(Cmd::Doctor { json, notify }) => run::doctor(&ctx()?, *json, *notify),
        Some(Cmd::Last { json, log }) => run::last(*json, *log),
        Some(Cmd::Changes {
            since,
            package,
            json,
        }) => run::changes(since, package.as_deref(), *json),
        Some(Cmd::History { n }) => run::history(*n),
        Some(Cmd::Schedule { action }) => {
            let ctx = ctx()?;
            match action {
                ScheduleCmd::Install { every, print } => {
                    run::schedule_install(&ctx, *every, *print)
                }
                ScheduleCmd::Remove => schedule::remove(&ctx.platform).map(|_| 0),
                ScheduleCmd::Status => schedule::status(&ctx),
            }
        }
        Some(Cmd::Sudoers { action }) => match action {
            SudoersCmd::Print => {
                print!("{}", run::sudoers_render(&ctx()?)?);
                Ok(0)
            }
            SudoersCmd::Install => {
                let rule = run::sudoers_render(&ctx()?)?;
                println!("Installing this rule to {}:\n\n{rule}", sudoers::PATH);
                sudoers::install(&rule).map(|_| 0)
            }
            SudoersCmd::Remove => sudoers::remove().map(|_| 0),
        },
    }
}
