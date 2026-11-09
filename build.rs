// the git short hash (and "-dirty" for uncommitted changes) goes into --version, so every lab result can name the exact build
fn main() {
    let run = |args: &[&str]| {
        std::process::Command::new("git")
            .args(args)
            .output()
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    };
    let h = run(&["rev-parse", "--short=8", "HEAD"]).unwrap_or_else(|| "nogit".into());
    let dirty = run(&["status", "--porcelain", "--", "."])
        .map(|s| !s.is_empty())
        .unwrap_or(false);
    println!(
        "cargo:rustc-env=U2N_GIT={}{}",
        h,
        if dirty { "-dirty" } else { "" }
    );
    println!("cargo:rerun-if-changed=src");
    println!("cargo:rerun-if-changed=.git/HEAD");
}
