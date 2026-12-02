//! Downloads, verifies, and unpacks the pinned CEF runtime into `CONN_GPUI_CEF_DIR`
//! (or the default Application Support directory) if not already installed.

use conn_web::WebRuntime;

fn main() {
    let runtime = WebRuntime::global();
    if runtime.is_installed() {
        if let Ok(dir) = runtime.install_dir() {
            println!(
                "conn-web: CEF {} already installed at {}",
                conn_web::CEF_VERSION,
                dir.display()
            );
        }
        return;
    }

    if let Err(err) = runtime.ensure_installed(|pct| {
        if pct % 10 == 0 || pct == 100 {
            eprintln!(
                "conn-web: downloading CEF {} ({pct}%)",
                conn_web::CEF_VERSION
            );
        }
    }) {
        eprintln!("conn-web: failed to install CEF: {err}");
        std::process::exit(1);
    }

    if let Ok(dir) = runtime.install_dir() {
        println!(
            "conn-web: installed CEF {} at {}",
            conn_web::CEF_VERSION,
            dir.display()
        );
    }
}
