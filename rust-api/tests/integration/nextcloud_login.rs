//! The Nextcloud login flow: the server contacts an address the user typed in, so what it will
//! talk to, and what of the reply it passes on, are both limited.

use crate::harness::*;

/// A fixture standing in for a Nextcloud server at `<fixtures>/<name>`, answering the login flow
/// v2 request with `reply`. Returns the address a user would type in.
fn nextcloud_at(app: &TestApp, name: &str, reply: Value) -> String {
    app.fixtures()
        .serve(&format!("{name}/index.php/login/v2"), Fixture::new("application/json", reply.to_string()));
    app.fixtures().url(name)
}

#[tokio::test(flavor = "multi_thread")]
async fn the_login_flow_passes_on_only_nextclouds_own_fields() {
    let app = TestApp::new().await;
    let user = app.user("syncer").await;
    let base = app.fixtures().url("nc");
    let nextcloud = nextcloud_at(
        &app,
        "nc",
        json!({
            "login": format!("{base}/login/v2/flow/abc"),
            "poll": { "token": "poll-token", "endpoint": format!("{base}/login/v2/poll") },
            "something_else": "never forwarded",
        }),
    );

    let reply = app
        .post("/api/data/initiate_nextcloud_login")
        .key(&user)
        .json(&json!({ "user_id": user.id, "nextcloud_url": nextcloud }))
        .send()
        .await
        .ok_json();

    assert_eq!(
        reply,
        json!({
            "login": format!("{base}/login/v2/flow/abc"),
            "poll": { "token": "poll-token", "endpoint": format!("{base}/login/v2/poll") },
        })
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_reply_that_is_not_a_login_flow_is_not_passed_on() {
    let app = TestApp::new().await;
    let user = app.user("syncer").await;
    // Whatever JSON some other service returns must not come back to the caller.
    let nextcloud = nextcloud_at(&app, "other", json!({ "instance_id": "i-0123", "users": ["root"] }));

    let reply = app
        .post("/api/data/initiate_nextcloud_login")
        .key(&user)
        .json(&json!({ "user_id": user.id, "nextcloud_url": nextcloud }))
        .send()
        .await;

    assert!(reply.status.is_client_error() || reply.status.is_server_error(), "{}", reply.status);
    assert!(!reply.text().contains("i-0123"), "{}", reply.text());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_poll_endpoint_on_another_host_is_refused() {
    let app = TestApp::new().await;
    let user = app.user("syncer").await;
    let base = app.fixtures().url("nc2");
    let nextcloud = nextcloud_at(
        &app,
        "nc2",
        json!({
            "login": format!("{base}/login/v2/flow/abc"),
            "poll": { "token": "poll-token", "endpoint": "http://elsewhere.example.invalid/login/v2/poll" },
        }),
    );

    app.post("/api/data/initiate_nextcloud_login")
        .key(&user)
        .json(&json!({ "user_id": user.id, "nextcloud_url": nextcloud.clone() }))
        .send()
        .await
        .assert_status(400);

    // The same rule when the app hands the endpoint back to start polling.
    app.post("/api/data/add_nextcloud_server")
        .key(&user)
        .json(&json!({
            "user_id": user.id,
            "token": "poll-token",
            "poll_endpoint": "http://elsewhere.example.invalid/login/v2/poll",
            "nextcloud_url": nextcloud,
        }))
        .send()
        .await
        .assert_status(400);
}

#[tokio::test(flavor = "multi_thread")]
async fn addresses_the_server_must_not_fetch_are_refused_before_any_request() {
    let app = TestApp::new().await;
    let user = app.user("syncer").await;

    // A query string would let the login path be appended to a URL of the caller's choosing.
    let with_query = format!("{}?next=", app.fixtures().url("nc3"));
    for address in [
        // The cloud metadata address can never be allowed.
        "http://169.254.169.254/",
        with_query.as_str(),
        "ftp://cloud.example.invalid/",
    ] {
        app.post("/api/data/initiate_nextcloud_login")
            .key(&user)
            .json(&json!({ "user_id": user.id, "nextcloud_url": address }))
            .send()
            .await
            .assert_status(400);
    }
    assert!(app.fixtures().hits("nc3/index.php/login/v2").is_empty());
}
