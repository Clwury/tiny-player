use super::*;

#[test]
fn failed_delete_preserves_auto_start_and_pending_counts_until_successful_persistence() {
    let mut controller = controller();
    controller.dispatch(ServerIntent::ToggleAutoStart("one".into()));
    let request = controller.begin_counts("one").unwrap();
    let change = controller.proposed_delete("one").unwrap();
    let result = controller.persist_catalog(change, |catalog| {
        assert!(catalog.servers.iter().all(|server| server.id != "one"));
        assert!(catalog.auto_start_server_id.is_none());
        anyhow::bail!("disk unavailable")
    });
    assert_eq!(result.unwrap_err().to_string(), "disk unavailable");
    assert_eq!(controller.auto_start_server().unwrap().id, "one");
    assert!(controller.counts_loading("one"));
    assert!(matches!(
        controller.finish_counts(
            &request,
            Ok(ItemCounts {
                movie_count: 17,
                ..Default::default()
            })
        ),
        CountResult::Saved
    ));
    controller.reset_counts("one");
    let late_request = controller.begin_counts("one").unwrap();
    let change = controller.proposed_delete("one").unwrap();
    controller.persist_catalog(change, |_| Ok(())).unwrap();
    assert!(controller.server("one").is_none());
    assert!(controller.auto_start_server().is_none());
    assert!(!controller.counts_loading("one"));
    assert!(matches!(
        controller.finish_counts(&late_request, Ok(ItemCounts::default())),
        CountResult::Ignored
    ));
    assert!(controller.proposed_delete("one").is_none());
}

#[test]
fn credential_fence_changes_only_after_edit_persistence_succeeds() {
    let mut controller = controller();
    let ServerCommand::Authenticate(request) =
        controller.dispatch(ServerIntent::SelectServer("two".into()))
    else {
        panic!("authentication required")
    };
    let mut edit = controller.server("two").unwrap().clone();
    edit.password = "new password".into();
    let edit = controller.merge_edited_server(edit).unwrap();
    let (change, id) = controller.proposed_save(edit.clone(), true).unwrap();
    assert_eq!(id, "two");
    assert!(
        controller
            .persist_catalog(change, |catalog| {
                assert_eq!(catalog.servers[1].password, "new password");
                anyhow::bail!("disk unavailable")
            })
            .is_err()
    );
    assert!(controller.server("two").unwrap().password.is_empty());
    assert!(matches!(
        controller.finish_authentication(
            &request,
            Ok(ServerLogin::SignedIn(Box::new(request.server.clone())))
        ),
        AuthResult::Ready(Ok(_))
    ));
    let ServerCommand::Authenticate(request) =
        controller.dispatch(ServerIntent::SelectServer("two".into()))
    else {
        panic!("authentication required")
    };
    let (change, _) = controller.proposed_save(edit, true).unwrap();
    controller.persist_catalog(change, |_| Ok(())).unwrap();
    assert_eq!(controller.server("two").unwrap().password, "new password");
    assert!(matches!(
        controller.finish_authentication(
            &request,
            Ok(ServerLogin::SignedIn(Box::new(request.server.clone())))
        ),
        AuthResult::Invalidated
    ));
    assert!(controller.server("two").unwrap().access_token.is_none());
}

#[test]
fn repeating_an_add_reuses_the_latest_session_only_for_unchanged_credentials_and_server() {
    for (remote, password) in [
        (Some("remote"), ""),
        (None, ""),
        (Some("remote"), "updated"),
        (None, "updated"),
        (Some("other"), ""),
    ] {
        let mut controller = controller();
        let saved = controller.server("one").unwrap().clone();
        let submission = AddServerSubmission {
            password: password.into(),
            ..(&saved).into()
        };
        let mut added = effect::prepare_server(&FakeGateway::default(), &submission, None).unwrap();
        added.server_id = remote.map(str::to_owned);
        added.server_name = None;
        controller.enter_workspace(Some(saved.id.clone()));
        controller.toggle_auto_start(&saved.id);
        controller.catalog.servers[0].icon_is_custom = true;
        controller.catalog.servers[0].icon_url = Some("manual".into());
        let counts = controller.begin_counts(&saved.id).unwrap();
        assert!(
            controller
                .apply_confirmed_login(&saved, confirmed_login("renewed"))
                .is_some()
        );
        assert!(matches!(
            controller.finish_counts(
                &counts,
                Ok(ItemCounts {
                    movie_count: 24,
                    series_count: 56,
                    ..Default::default()
                })
            ),
            CountResult::Saved
        ));

        let (change, id) = controller.proposed_save(added, false).unwrap();
        assert_eq!(id, saved.id);
        controller.persist_catalog(change, |_| Ok(())).unwrap();
        assert_eq!(controller.catalog.servers.len(), 3);
        let merged = controller.auto_start_server().unwrap();
        assert_eq!(merged.added_at_unix, saved.added_at_unix);
        assert_eq!(merged.password, password);
        if remote == Some("other") {
            assert_eq!(merged.server_id.as_deref(), Some("other"));
            assert!(merged.user_id.is_none() && merged.access_token.is_none());
            assert!(merged.item_counts.is_none());
            assert!(merged.icon_url.is_none() && !merged.icon_is_custom);
            assert!(!controller.counts.contains_key(&id));
        } else {
            if password == saved.password {
                assert_eq!(merged.user_id, saved.user_id);
                assert_eq!(merged.access_token.as_deref(), Some("renewed"));
            } else {
                assert!(merged.user_id.is_none() && merged.access_token.is_none());
            }
            assert_eq!(merged.server_id, saved.server_id);
            assert_eq!(merged.server_name, saved.server_name);
            assert_eq!(merged.item_counts.as_ref().unwrap().movie_count, 24);
            assert_eq!(controller.counts[&id].series_count, 56);
            assert_eq!(merged.icon_url.as_deref(), Some("manual"));
            assert!(merged.icon_is_custom);
            if password != saved.password {
                assert!(controller.begin_counts(&id).is_none());
            }
        }
    }
}

#[test]
fn background_server_info_cannot_override_newer_sessions_names_or_manual_icons() {
    let mut controller = controller();
    let expected = controller.server("one").unwrap().clone();
    let info = PublicSystemInfo {
        id: expected.server_id.clone(),
        server_name: Some("Updated".into()),
    };
    let changed_server = PublicSystemInfo {
        id: Some("another".into()),
        ..info.clone()
    };
    assert!(!controller.apply_system_info(&expected, changed_server));
    for field in ["password", "token", "name", "endpoint"] {
        let current = &mut controller.catalog.servers[0];
        *current = expected.clone();
        match field {
            "password" => current.password = "edited".into(),
            "token" => current.access_token = Some("renewed".into()),
            "name" => current.server_name = Some("Newer".into()),
            _ => current.endpoint.address = "other.example".into(),
        }
        assert!(!controller.apply_system_info(&expected, info.clone()));
    }
    controller.catalog.servers[0] = CachedServer {
        icon_url: Some("manual".into()),
        icon_is_custom: true,
        ..expected.clone()
    };
    assert!(controller.apply_system_info(&expected, info.clone()));
    assert!(!controller.apply_system_info(&expected, info));
    let updated = controller.server("one").unwrap();
    assert_eq!(updated.server_name.as_deref(), Some("Updated"));
    assert_eq!(updated.icon_url.as_deref(), Some("manual"));
    assert!(updated.icon_is_custom);
}
