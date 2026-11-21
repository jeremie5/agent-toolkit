fn main() -> anyhow::Result<()> {
    goal_ledger::run(std::env::args().map(Into::into).collect())
}
