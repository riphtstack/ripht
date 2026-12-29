fn main() -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(unix)]
    ripht::build::embed_app("app")?;
    Ok(())
}
