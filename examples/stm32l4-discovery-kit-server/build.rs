// Cargo does not read .env files. Pass each KEY=VALUE line to the compiler,
// unless the same variable is already set in the environment.
fn main() {
    println!("cargo:rerun-if-changed=.env");
    let Ok(env) = std::fs::read_to_string(".env") else {
        return;
    };
    for line in env.lines().map(str::trim) {
        if line.starts_with('#') {
            continue;
        }
        if let Some((key, value)) = line.split_once('=') {
            let key = key.trim();
            println!("cargo:rerun-if-env-changed={key}");
            if std::env::var_os(key).is_none() {
                println!("cargo:rustc-env={key}={}", value.trim());
            }
        }
    }
}
