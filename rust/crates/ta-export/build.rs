use std::{env, fs, io};

fn main() {
    const MANIFEST: &str = "../../../pyproject.toml";
    const BUNDLED_VERSION: &str = env!("CARGO_PKG_VERSION");
    println!("cargo:rerun-if-env-changed=TA_APP_VERSION");
    let version = match fs::read_to_string(MANIFEST) {
        Ok(text) => {
            println!("cargo:rerun-if-changed={MANIFEST}");
            let project = text.parse::<toml::Table>().expect("invalid pyproject.toml");
            project["project"]["version"]
                .as_str()
                .expect("missing project.version")
                .to_owned()
        }
        // Rust-only image builds omit the Python manifest. Release builds can
        // pass its project.version through the builder environment instead.
        Err(err) if err.kind() == io::ErrorKind::NotFound => env::var("TA_APP_VERSION")
            .unwrap_or_else(|_| {
                println!("cargo:warning=pyproject.toml absent, using bundled app version {BUNDLED_VERSION}");
                BUNDLED_VERSION.into()
            }),
        Err(err) => panic!("cannot read {MANIFEST}: {err}"),
    };
    assert!(!version.trim().is_empty() && !version.contains(['\r', '\n']));
    println!("cargo:rustc-env=TA_APP_VERSION={version}");
}
