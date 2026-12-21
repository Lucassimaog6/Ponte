fn main() -> anyhow::Result<()> {
    ponte_telemetry::init("ponte-gui");
    tracing::warn!("ponte-gui ainda é um esqueleto");
    Ok(())
}
