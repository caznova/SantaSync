use super::*;

fn assert_rotated(c: &mut Client, old: &Value, new: &str) {
    c.call("lock", json!({}));
    assert_eq!(
        c.request("unlock_password", json!({"password":old}))["error"]["code"],
        "wrong_password"
    );
    c.call("unlock_password", json!({"password":new}));
}

#[test]
fn rotate_with_password_preserves_data_and_recovery() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let setup = config(&server);
    let old = &setup["password"];
    let init = c.call("init_vault", setup.clone());
    let path = tmp.path().join("original.txt");
    fs::write(&path, b"before rotation").unwrap();
    let file = c.call("upload_file", json!({"local_path":path}));

    let params = json!({"current_password":old,"new_password":"updated"});
    assert_eq!(
        c.request(
            "change_password",
            json!({"current_password":"wrong","new_password":"updated"})
        )["error"]["code"],
        "wrong_password"
    );
    c.call("lock", json!({}));
    assert_eq!(
        c.request("change_password", params.clone())["error"]["code"],
        "locked"
    );
    c.call("unlock_password", json!({"password":old}));
    assert_eq!(c.call("change_password", params), json!({"ok":true}));
    assert_rotated(&mut c, old, "updated");

    let read = c.call("read_file_preview", json!({"id":file["node"]["id"]}));
    assert_eq!(
        read["data_b64"],
        data_encoding::BASE64.encode(b"before rotation")
    );
    c.call("lock", json!({}));
    c.call(
        "unlock_recovery_key",
        json!({"recovery_key":init["recovery_key"]}),
    );
}

#[test]
fn validate_inputs_then_reset_with_recovery() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let setup = config(&server);
    let old = &setup["password"];
    let init = c.call("init_vault", setup.clone());
    let key = &init["recovery_key"];
    for p in [
        json!({"new_password":"" ,"current_password":old}),
        json!({"current_password":old}),
        json!({"new_password":123,"current_password":old}),
        json!({"new_password":"reset","current_password":old,"recovery_key":key}),
        json!({"new_password":"reset"}),
        json!({"new_password":"reset","current_password":""}),
        json!({"new_password":"reset","recovery_key":""}),
        json!({"new_password":"reset","current_password":null,"recovery_key":key}),
        json!({"new_password":"reset","recovery_key":"not a recovery key"}),
    ] {
        assert_eq!(
            c.request("change_password", p)["error"]["code"],
            "invalid_argument"
        );
    }
    // A correctly encoded key for a different master is not a parse error.
    assert_eq!(
        c.request(
            "change_password",
            json!({"new_password":"reset","recovery_key":"A".repeat(52)})
        )["error"]["code"],
        "wrong_password"
    );
    assert_eq!(
        c.call(
            "change_password",
            json!({"new_password":"reset","recovery_key":key})
        ),
        json!({"ok":true})
    );
    assert_rotated(&mut c, old, "reset");
}

#[test]
fn rotate_recovery_key_invalidates_old_and_preserves_password() {
    let tmp = tempdir().unwrap();
    let server = TestServer::start().unwrap();
    let mut c = Client::open(&tmp.path().join("state"));
    let setup = config(&server);
    let pw = &setup["password"];
    let init = c.call("init_vault", setup.clone());
    let rk1 = init["recovery_key"].as_str().unwrap().to_string();
    let vault_id = init["vault_id"].as_str().unwrap().to_string();

    for p in [
        json!({}),
        json!({"current_password":""}),
        json!({"recovery_key":""}),
        json!({"current_password":pw,"recovery_key":rk1}),
        json!({"recovery_key":"not a recovery key"}),
    ] {
        assert_eq!(
            c.request("rotate_recovery_key", p)["error"]["code"],
            "invalid_argument"
        );
    }
    assert_eq!(
        c.request("rotate_recovery_key", json!({"current_password":"wrong"}))["error"]["code"],
        "wrong_password"
    );

    let rot1 = c.call("rotate_recovery_key", json!({"current_password":pw}));
    assert_eq!(rot1["vault_id"], vault_id);
    assert_eq!(rot1["unconfirmed"], false);
    let rk2 = rot1["recovery_key"].as_str().unwrap().to_string();
    assert_ne!(rk2, rk1);

    c.call("lock", json!({}));
    assert_eq!(
        c.request("unlock_recovery_key", json!({"recovery_key":rk1}))["error"]["code"],
        "wrong_password"
    );
    c.call("unlock_recovery_key", json!({"recovery_key":rk2}));

    let rot2 = c.call("rotate_recovery_key", json!({"recovery_key":rk2}));
    let rk3 = rot2["recovery_key"].as_str().unwrap().to_string();
    assert_ne!(rk3, rk2);

    c.call("lock", json!({}));
    assert_eq!(
        c.request("unlock_recovery_key", json!({"recovery_key":rk2}))["error"]["code"],
        "wrong_password"
    );
    c.call("unlock_recovery_key", json!({"recovery_key":rk3}));
    c.call("lock", json!({}));
    c.call("unlock_password", json!({"password":pw}));
}
