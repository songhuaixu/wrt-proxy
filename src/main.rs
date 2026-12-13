use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use crate::backend::Backend;

mod app;
mod backend;
mod commands;
mod core;
mod exit_score;
mod route_match;
mod terminal;
mod view;

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if let Some((mode, operation)) = args.split_first()
        && mode == "--core"
    {
        return exit(core::run(operation));
    }
    exit(run(args))
}

/// A failure the panel can recover from exits with its own code; any other exits 1.
fn exit(result: Result<(), String>) -> ExitCode {
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            core::outcome::take(&error)
                .map_or(ExitCode::FAILURE, |kind| ExitCode::from(kind.exit_code()))
        }
    }
}

fn run(args: Vec<OsString>) -> Result<(), String> {
    let (root, args) = match args.as_slice() {
        [flag, root, args @ ..] if flag == "--router-root" && Path::new(root).is_absolute() => {
            (Path::new(root), args)
        }
        [flag, ..] if flag == "--router-root" => return Err("请指定绝对路由器根目录。".into()),
        args => (Path::new("/"), args),
    };
    let interactive = io::stdin().is_terminal() && io::stdout().is_terminal();
    let open = |backend| terminal::run(backend).map_err(|error| error.to_string());
    match args {
        [flag] if flag == "--version" => {
            println!("wrt-proxy {}", env!("CARGO_PKG_VERSION"));
            Ok(())
        }
        [flag] if flag == "--self-check" => Backend::native(root.into())?.check(),
        [flag, path] if flag == "--self-check" => Backend::new(path.into())?.check(),
        [flag, path] if flag == "--backend" => open(Backend::new(path.into())?),
        [path] if Path::new(path).is_absolute() => open(Backend::new(PathBuf::from(path))?),
        [] if interactive => open(Backend::native(root.into())?),
        args => core::cli::run(root, args),
    }
}
