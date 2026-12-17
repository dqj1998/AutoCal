#[cfg(unix)]
mod acceptance;
#[cfg(unix)]
mod artifact;
#[cfg(unix)]
mod attachments;
#[cfg(unix)]
mod auth;
#[cfg(unix)]
mod backup;
#[cfg(unix)]
mod calendar;
#[cfg(unix)]
mod clock;
#[cfg(unix)]
mod config;
#[cfg(unix)]
mod coordinator;
#[cfg(unix)]
mod discovery;
#[cfg(unix)]
mod gate;
#[cfg(unix)]
mod git;
#[cfg(unix)]
mod handoff;
#[cfg(unix)]
mod m1;
#[cfg(unix)]
mod ops;
#[cfg(unix)]
mod outbox;
#[cfg(unix)]
mod regression;
mod sandbox;
#[cfg(unix)]
mod scheduler;
#[cfg(unix)]
mod supervisor;
#[cfg(unix)]
mod window;
#[cfg(unix)]
mod workspace;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().skip(1).collect();
    match args.as_slice() {
        #[cfg(unix)]
        [config, check, path] if config == "config" && check == "check" => {
            match m1::run(&["check".into(), path.clone()]) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("AutoCal configuration: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [calendar, acceptance, path, approval]
            if calendar == "calendar"
                && acceptance == "acceptance"
                && approval == "--approved-three-events" =>
        {
            match acceptance::run(std::path::Path::new(path)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("AutoCal bounded Calendar acceptance: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        [command] if command == "--version" => {
            println!("autocal {}", env!("CARGO_PKG_VERSION"));
            ExitCode::SUCCESS
        }
        #[cfg(unix)]
        [command, ..]
            if matches!(
                command.as_str(),
                "runs" | "doctor" | "install" | "cleanup" | "outbox" | "clock" | "backup"
            ) =>
        {
            match ops::run(&args) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("AutoCal: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [command, path] if command == "serve" => {
            match coordinator::serve(std::path::Path::new(path), None) {
                Ok(()) => ExitCode::SUCCESS,
                Err(_) => {
                    eprintln!(
                        "AutoCal service failed; inspect private configuration and durable run state. No automatic replay."
                    );
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [command, path, fixture] if command == "serve-fixture" => {
            match coordinator::serve(
                std::path::Path::new(path),
                Some(std::path::PathBuf::from(fixture)),
            ) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("AutoCal fixture service failed: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [phase, command, path] if phase == "auth" => {
            let result = (|| {
                let config = config::Config::load(std::path::Path::new(path))?;
                let credentials = config.oauth.ok_or("oauth_configuration_required")?;
                match command.as_str() {
                    "refresh" => {
                        tokio::runtime::Builder::new_current_thread()
                            .enable_all()
                            .build()
                            .map_err(|_| "oauth_runtime_unavailable")?
                            .block_on(credentials.refresh(true))?;
                        println!("OAuth refresh saved privately; no token displayed.");
                        Ok(())
                    }
                    "status" => {
                        println!("{}", credentials.status()?);
                        Ok(())
                    }
                    "login" => tokio::runtime::Builder::new_current_thread()
                        .enable_all()
                        .build()
                        .map_err(|_| "oauth_runtime_unavailable")?
                        .block_on(credentials.login()),
                    _ => Err("Usage: autocal auth status|login <private-config.json>".into()),
                }
            })();
            match result {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("AutoCal: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [phase, rest @ ..] if phase == "m1" => match m1::run(rest) {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("M1 FAILED: {error}");
                ExitCode::FAILURE
            }
        },
        #[cfg(unix)]
        [phase, command, config] if phase == "m0" && command == "coordinator" => {
            match coordinator::run(std::path::Path::new(config)) {
                Ok(()) => ExitCode::SUCCESS,
                Err(error) => {
                    eprintln!("M0 coordinator FAILED: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        #[cfg(unix)]
        [phase, command] if phase == "m0" && command == "gate" => match gate::probe() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("M0 gate probe FAILED: {error}");
                ExitCode::FAILURE
            }
        },
        #[cfg(unix)]
        [phase, command, state, repository, owner] if phase == "m0" && command == "gate-worker" => {
            match gate::worker(
                std::path::Path::new(state),
                std::path::Path::new(repository),
                owner,
            ) {
                Ok(code) => ExitCode::from(code),
                Err(error) => {
                    eprintln!("M0 gate worker FAILED: {error}");
                    ExitCode::FAILURE
                }
            }
        }
        [phase, command] if phase == "m0" && command == "sandbox" => match sandbox::probe() {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("M0 sandbox probe FAILED: {error}");
                ExitCode::FAILURE
            }
        },
        [help] if help == "--help" || help == "-h" => {
            println!(
                "AutoCal local M1–M4 (not a v1 release)\n\
                 autocal --version\n\
                 autocal config check <private-config.json>\n\
                 autocal auth status|refresh|login <private-config.json>\n\
                 autocal serve <private-config.json>\n\
                 autocal serve-fixture <private-config.json> <fixture-directory>\n\
                 autocal doctor|cleanup --config <private-config.json>\n\
                 autocal install <package-directory> --config <private-config.json>\n\
                 autocal runs list|show <run-id> --config <private-config.json>\n\
                 autocal runs resolve <run-id> --operator NAME --reason REASON --evidence EVIDENCE --confirm-run ID --confirm-stopped ID --config FILE\n\
                 autocal runs accept <run-id> --operator NAME --reason REASON --evidence EVIDENCE --confirm-run ID --confirm-verified ID --config FILE\n\
                 autocal runs rerun <run-id> --event NEW --operator NAME --confirm-original ID --confirm-event NEW --config FILE\n\
                 autocal m1 check|inspect <private-config.json>\n\
                 autocal m1 simulate <private-config.json> <fixture.json> <utc-ms>\n\
                 autocal m1 scan-claim <private-config.json> --calendar-access-approved [private-access-token-file]\n\
                 autocal m0 sandbox|gate|coordinator <private-config.json>\n\
                 serve executes tasks; m1 never executes. Live provider/Telegram/deployment require explicit operational approval. See README for recovery and release gates."
            );
            ExitCode::SUCCESS
        }
        _ => {
            eprintln!("Usage: autocal --help");
            ExitCode::from(2)
        }
    }
}
