use super::*;

#[test]
fn normalizes_hosts() {
    for (input, expected) in [
        ("127.0.0.1:11434", "http://127.0.0.1:11434"),
        ("0.0.0.0", "http://127.0.0.1:11434"),
        ("gpu-box", "http://gpu-box:11434"),
        ("[::1]", "http://[::1]:11434"),
        ("http://gpu-box:8080/", "http://gpu-box:8080"),
        ("http://proxy.lan/ollama", "http://proxy.lan/ollama"),
    ] {
        assert_eq!(normalize_host(input), expected);
    }
}
