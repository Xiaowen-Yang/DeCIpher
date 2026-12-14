#[tokio::main]
async fn main() -> std::io::Result<()> {
    decipher_cli::run().await
}
