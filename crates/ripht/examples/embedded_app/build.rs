fn main() -> Result<(), Box<dyn std::error::Error>> {
    ripht::build::embed_app("hello", "public/index.php")?;
    Ok(())
}
