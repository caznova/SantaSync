use ssync_net::{HttpRemote, RemoteError};

const TOKEN: &str = "test-only-origin-validation-token";

#[test]
fn only_complete_server_addresses_are_accepted() {
    for url in [
        "http://:8080",
        "http:///prefix",
        "http://host:0",
        "http://host:",
        "http://host:+80",
        "http://[host]",
        "http://[::1]suffix",
        "http://[::1]x:80",
        "https://@host",
        "http://host?",
        "http://host/#",
        "http://host\\other",
        "http://host%40other",
        "http://host/%zz",
        "http://host/a%20b",
        "http://host/p/./sub",
        "http://host/p/..",
        "http://host//sub",
        "https://host:65535/v1/",
        "http://127.1",
        "http://2130706433",
        "http://0x7f.0.0.1",
        "http://0x7f000001",
        "http://256.0.0.1",
        "http://1.2.3.4.5",
    ] {
        assert!(
            matches!(HttpRemote::new(url, TOKEN), Err(RemoteError::BadRequest(_))),
            "{url}"
        );
    }
    for url in [
        "http://host:1",
        "https://host:65535/v1",
        "http://[::1]:0080/a@b",
        "http://010.000.000.001",
        "http://example.test./",
    ] {
        assert!(HttpRemote::new(url, TOKEN).is_ok(), "{url}");
    }
}

#[test]
fn an_unexpanded_template_is_not_a_literal_uri_prefix() {
    assert!(HttpRemote::new("https://example.test/tenant@home", TOKEN).is_ok());
    assert!(matches!(
        HttpRemote::new("https://example.test/{tenant}", TOKEN),
        Err(RemoteError::BadRequest(_))
    ));
}

#[test]
fn prefix_round_trips_literal_pchars_only() {
    let url = "https://example.test/aZ09-._~/!$&'()*+,;=:@";
    assert_eq!(
        HttpRemote::new(url, TOKEN).unwrap().normalized_url(),
        format!("{url}/v1")
    );
    for c in ['"', '[', ']', '^', '`', '|', '<', '>', 'é'] {
        let url = format!("https://example.test/ok/a{c}b");
        assert!(
            matches!(
                HttpRemote::new(&url, TOKEN),
                Err(RemoteError::BadRequest(_))
            ),
            "{c}"
        );
    }
}

#[test]
fn normalized_url_is_the_reusable_request_base() {
    let url = HttpRemote::new("HTTP://010.0.00.001:00081/root", TOKEN)
        .unwrap()
        .normalized_url();
    assert_eq!(url, "http://10.0.0.1:81/root/v1");
    assert_eq!(HttpRemote::new(&url, TOKEN).unwrap().normalized_url(), url);
}

#[test]
fn invalid_explicit_port_is_not_an_origin() {
    // Construction only. These settings must fail before looking up any host.
    for address in ["http://localhost:65536", "https://localhost:invalid"] {
        assert!(
            matches!(
                HttpRemote::new(address, "test-only-origin-validation-token"),
                Err(RemoteError::BadRequest(_))
            ),
            "accepted invalid server address {address}"
        );
    }
}
