use marshal_infinitary::cli;

#[tokio::main]
async fn main() {
    let code = cli::main(std::env::args().skip(1).collect(), cli::process_io()).await;
    // The service and mcp halves keep client threads alive until told to stop; a
    // finished command must not wait on them.
    std::process::exit(code);
}
