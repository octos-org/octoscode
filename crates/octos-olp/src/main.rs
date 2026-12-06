//! `octoloop` CLI binary — OctoLoop outer-loop orchestration entrypoint.

fn main() {
    let args: Vec<String> = std::env::args().collect();
    match octos_olp::cmd::dispatch(args.clone()) {
        Ok(Some(code)) => std::process::exit(code),
        Ok(None) => {
            // Bare `octoloop` or `octoloop <olp-group> ...` defaults to `olp`.
            let rest: Vec<String> = args.into_iter().skip(1).collect();
            std::process::exit(octos_olp::cmd::olp::run(&rest));
        }
        Err(err) => {
            eprintln!("octoloop: {err}");
            std::process::exit(1);
        }
    }
}
