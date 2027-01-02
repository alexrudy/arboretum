use std::ffi::OsString;

use npm_rs::*;
use vergen_gitcl::{Emitter, Gitcl};

/// Directories to look for `npm` in when the environment's own `PATH` doesn't
/// have it, such as when cargo is started from an editor.
fn fallback_dirs() -> Vec<std::path::PathBuf> {
    let mut dirs: Vec<std::path::PathBuf> =
        ["/bin", "/usr/bin", "/usr/local/bin", "/opt/homebrew/bin"]
            .into_iter()
            .map(Into::into)
            .collect();

    if let Some(home) = std::env::home_dir() {
        let fnm = home.join(".local/share/fnm/aliases/default/bin");
        if fnm.exists() {
            dirs.push(fnm);
        }
    }

    dirs
}

/// What the web UI is built from. Cargo watches every file by default, but not once a build script
/// names any, as finding the commit does.
const WEB_SOURCES: &[&str] = &[
    "build.rs",
    "web/src",
    "web/static",
    "web/package.json",
    "web/package-lock.json",
    "web/svelte.config.js",
    "web/tsconfig.json",
    "web/vite.config.ts",
];

/// Record the commit being built, for the version string.
fn emit_commit() -> Result<(), Box<dyn std::error::Error>> {
    // The short hash of the latest commit.
    let git = Gitcl::builder().sha(true).build();

    // `default_on_error` keeps builds without a git checkout working.
    Emitter::default()
        .default_on_error()
        .add_instructions(&git)?
        .emit()?;
    Ok(())
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    emit_commit()?;
    for source in WEB_SOURCES {
        println!("cargo::rerun-if-changed={source}");
    }

    // The caller's `PATH` comes first, so the Node that CI or the user chose
    // wins over whatever is installed system-wide.
    let inherited = std::env::var_os("PATH").unwrap_or_default();
    let path: OsString =
        std::env::join_paths(std::env::split_paths(&inherited).chain(fallback_dirs()))?;

    let exit_status = NpmEnv::default()
        .with_node_env(&NodeEnv::from_cargo_profile().unwrap_or_default())
        .set_path(concat!(env!("CARGO_MANIFEST_DIR"), "/web"))
        .with_env("PATH", path)
        .init_env()
        .custom("install", Some(&["--include", "dev"]))
        .run("build")
        .exec()?;
    if exit_status.success() {
        Ok(())
    } else {
        Err("npm build failed".into())
    }
}
