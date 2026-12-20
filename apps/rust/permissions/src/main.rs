use std::env;
use std::path::PathBuf;
use std::sync::Arc;

use permissions::book::Book;
use permissions::gopath;
use permissions::service::{Service, run};

fn log(message: &str, error: &str) {
    eprintln!("level=ERROR msg=\"{message}\" error=\"{error}\"");
}

#[tokio::main]
async fn main() {
    let data = env::var("POLYMUX_PLUGIN_DATA").unwrap_or_default();
    let file = if data.is_empty() {
        "rules.json".to_string()
    } else {
        gopath::join(&[&data, "rules.json"])
    };
    // Rules that can't be read stop the service, which leaves the gate blocking rather than open.
    let book = Book::open(PathBuf::from(file)).unwrap_or_else(|error| {
        log("read rules", &error);
        std::process::exit(1);
    });
    let token = env::var("POLYMUX_PLUGIN_TOKEN").unwrap_or_default();
    let service = Service::new(book, gopath::dir(&data), token);
    let port = env::var("POLYMUX_PLUGIN_PORT").unwrap_or_default();
    if let Err(error) = run(Arc::new(service), &port).await {
        log("polymux-permissions stopped", &error);
        std::process::exit(1);
    }
}
