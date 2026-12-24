use super::*;
#[path = "../../../tests/support/immich.rs"]
mod mock;
use mock::{ALBUM, ASSET, ME, server};

#[test]
fn server_roots_reject_embedded_secrets_and_unsafe_schemes() {
    assert_eq!(api_root(" https://example.net/sub/api/ ").unwrap(), "https://example.net/sub/api");
    assert_eq!(api_root("http://[::1]:2283").unwrap(), "http://[::1]:2283/api");
    for url in ["file:///tmp", "https://a:b@host", "ftp://example.org", "https://host/?key=bad", "https://host#tag", "bad"] {
        assert_eq!(api_root(url), Err(Error::Address));
    }
}

#[test]
fn password_exchanged_once_and_albums_managed_with_bearer() {
    let (url, requests) = server(vec![
        (200, r#"{"major":3}"#),
        (200, r#"{"accessToken":"session-1"}"#),
        (200, ME),
        (200, "[]"),
        (201, ALBUM),
        (200, ALBUM),
        (200, r#"[{"success":false,"error":"duplicate","id":"photo-1"}]"#),
        (200, r#"[{"success":false,"error":"no_permission","id":"photo-1"}]"#),
    ]);
    let client = Client::connect(&url, SignIn::Password { email: "a@example.net".into(), password: "only-login".into() }).unwrap();
    assert_eq!(client.keyring_secret(), b"Bearer session-1");
    assert!(client.albums().unwrap().is_empty());
    let album = client.save_album(None, "Estiu", "2026").unwrap();
    client.save_album(Some(&album.id), "Estiu", "Canvi").unwrap();
    client.add_to_album(&album.id, "photo-1").unwrap();
    assert_eq!(client.add_to_album(&album.id, "photo-1"), Err(Error::Album));
    assert_eq!(client.add_to_album("../escape", "photo-1"), Err(Error::Response));
    let req = requests.join().unwrap();
    assert!(req[1].starts_with("POST /photos/api/auth/login ") && req[1].contains("only-login"));
    assert!(req[2..].iter().all(|r| r.to_lowercase().contains("authorization: bearer session-1") && !r.contains("only-login")));
    let payload: serde_json::Value = serde_json::from_str(req[4].split_once("\r\n\r\n").unwrap().1).unwrap();
    assert_eq!(payload["albumName"], "Estiu");
    assert!(req[5].starts_with("PATCH /photos/api/albums/album-1 "));
    assert!(req[6].starts_with("PUT /photos/api/albums/album-1/assets "));
}

#[test]
fn uploads_stream_multipart_and_use_version_specific_metadata() {
    for version in [2, 3, 4] {
        let v = match version {
            2 => r#"{"major":2}"#,
            3 => r#"{"major":3}"#,
            _ => r#"{"major":4}"#,
        };
        let (url, requests) = server(vec![(200, v), (200, ME), (201, ASSET), (200, "{}")]);
        let client = Client::connect(&url, SignIn::ApiKey("test-key".into())).unwrap();
        let file = std::env::temp_dir().join(format!("nv-immich-{}-{}.jpg", std::process::id(), version));
        std::fs::write(&file, b"mock-export").unwrap();
        let photo = Photo {
            frame_id: "frame-1".into(),
            created: "2026-01-02T00:00:00Z".into(),
            modified: "2026-01-03T00:00:00Z".into(),
            description: "Platja".into(),
            date_taken: Some("1996-05-01T10:00:00Z".into()),
            coordinates: Some([41.3, 2.1]),
            favourite: true,
            sidecar: Some(b"<xmp/>".to_vec()),
        };
        let asset = client.upload(&file, &photo).unwrap();
        assert_eq!(asset.status, Status::Created);
        client.update_metadata(&asset.id, &photo).unwrap();
        std::fs::remove_file(file).unwrap();
        let req = requests.join().unwrap();
        assert!(req[1..].iter().all(|r| r.to_lowercase().contains("x-api-key: test-key")));
        let upload = &req[2];
        for field in ["multipart/form-data; boundary=", "name=\"assetData\"", "mock-export\r\n", "sidecarData", "<xmp/>", "fileCreatedAt", "fileModifiedAt"] {
            assert!(upload.contains(field), "missing {field}");
        }
        assert_eq!(upload.contains("deviceAssetId"), version < 3);
        assert!(req[3].starts_with(if version >= 4 { "PATCH " } else { "PUT " }));
        assert!(req[3].contains("1996-05-01T10:00:00Z") && req[3].contains("Platja") && req[3].contains("longitude") && req[3].contains("latitude"));
    }
}

#[test]
fn redirects_and_expired_credentials_are_not_retried_or_echoed() {
    for (status, expected) in [(302, Error::Redirect), (401, Error::Credentials), (403, Error::Forbidden), (503, Error::Http(503))] {
        let (url, requests) = server(vec![(200, r#"{"major":3}"#), (status, "secret body")]);
        assert_eq!(Client::from_keyring(&url, "Bearer test-only".into()).err(), Some(expected));
        assert_eq!(requests.join().unwrap().len(), 2);
    }
}
