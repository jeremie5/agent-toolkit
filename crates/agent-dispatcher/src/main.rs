fn main() {
    if let Err(error) = agent_dispatcher::run(std::env::args_os().collect()) {
        if let Some(cli_error) = error.downcast_ref::<clap::Error>() {
            let kind = cli_error.kind();
            let _ = cli_error.print();
            let code = if matches!(
                kind,
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                0
            } else {
                2
            };
            std::process::exit(code);
        }
        eprintln!("agent-dispatcher: {error:#}");
        std::process::exit(1);
    }
}
