//! Print tool capabilities discovered by the SDK.

use paperforge_sdk::PaperForgeClient;

fn main() {
    let client = PaperForgeClient::new();
    match serde_json::to_string_pretty(&client.capabilities()) {
        Ok(text) => println!("{text}"),
        Err(error) => {
            eprintln!("failed to serialize capabilities: {error}");
            std::process::exit(1);
        }
    }
}
