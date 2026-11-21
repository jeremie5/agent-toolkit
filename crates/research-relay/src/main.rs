fn main() -> anyhow::Result<()> {
    research_relay::run(std::env::args_os().collect())
}
