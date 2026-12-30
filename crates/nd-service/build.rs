//! Stamps the build date that `--version` and the About dialog print.
//!
//! `pkgbuild/PKGBUILD` names each package with `date +%y.%m.%d`. The same command
//! runs here because it applies the local time zone, which the standard library
//! cannot. `SOURCE_DATE_EPOCH` wins when a reproducible build sets it.

fn main() {
    println!("cargo::rerun-if-env-changed=SOURCE_DATE_EPOCH");
    // Rerun whenever an input of the programs changes, so the stamp is their
    // real build date; Cargo cannot expire a script by the clock.
    for input in [
        "build.rs",
        "../../crates",
        "../../vendor",
        "../../Cargo.lock",
        "../../Cargo.toml",
    ] {
        println!("cargo::rerun-if-changed={input}");
    }

    let mut date = std::process::Command::new("date");
    date.arg("+%y.%m.%d");
    if let Ok(epoch) = std::env::var("SOURCE_DATE_EPOCH") {
        date.arg(format!("--date=@{epoch}"));
    }
    let output = date.output().expect("running `date` to stamp the build");
    let build_date = String::from_utf8(output.stdout).expect("`date` output is not text");
    let build_date = build_date.trim();
    assert!(
        output.status.success() && !build_date.is_empty(),
        "`date` did not print the build date: {}",
        String::from_utf8_lossy(&output.stderr).trim()
    );
    println!("cargo::rustc-env=BIGNETSCREEN_BUILD_DATE={build_date}");
}
