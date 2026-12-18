fn main() -> serde_json::Result<()> {
    serde_json::to_writer(std::io::stdout().lock(), &fleet_telemetry::meters::sample())
}
