fn main() {
    if let Err(error) = tmp_ttl::run(std::env::args_os().collect()) {
        if let Some(parse_error) = error.downcast_ref::<clap::Error>() {
            let _ = parse_error.print();
            std::process::exit(parse_error.exit_code());
        }
        eprintln!("tmp-ttl: {error:#}");
        std::process::exit(1);
    }
}
