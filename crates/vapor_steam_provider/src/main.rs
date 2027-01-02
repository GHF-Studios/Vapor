use std::io::{self, Read, Write};
use vapor_steam::{MAX_MESSAGE_BYTES, decode_request, encode_response};

fn main() {
    if let Err(error) = run() {
        eprintln!("Vapor Steam provider: {error}");
        std::process::exit(2);
    }
}

fn run() -> Result<(), String> {
    let mut request_bytes = Vec::new();
    io::stdin()
        .take((MAX_MESSAGE_BYTES + 1) as u64)
        .read_to_end(&mut request_bytes)
        .map_err(|error| format!("could not read provider request: {error}"))?;
    if request_bytes.len() > MAX_MESSAGE_BYTES {
        return Err("provider request exceeds the message size limit".to_owned());
    }
    let request = decode_request(&request_bytes)?;
    let response = vapor_steam_provider::handle_request(request);
    let encoded = encode_response(&response)?;
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&encoded)
        .and_then(|()| stdout.write_all(b"\n"))
        .and_then(|()| stdout.flush())
        .map_err(|error| format!("could not write provider response: {error}"))
}
