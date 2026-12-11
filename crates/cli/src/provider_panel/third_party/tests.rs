use super::*;
use models_dev::{Protocol as Wire, ThirdPartyModel};

fn provider(i: usize) -> ThirdPartyProvider {
    ThirdPartyProvider {
        name: format!("Vendor {i:02}"),
        id: format!("Service {i}"),
        base_url: format!("https://node-{i}.example/v1"),
        protocol: Wire::OpenaiResponses,
        key_env: Some("VENDOR_API_KEY".into()),
        doc: None,
        models: vec![ThirdPartyModel {
            id: "chat".into(),
            name: "Chat".into(),
            context: Some(128000),
            max_output: Some(8192),
            input_image: true,
            reasoning: false,
            tool_call: true,
        }],
    }
}

fn state() -> PanelState {
    PanelState {
        third_party: Section::Closed,
        tab: Tab::Provider,
        view: View::Overview,
        providers: vec![],
        active_provider_id: String::new(),
        active_model_id: String::new(),
        filter: String::new(),
        selected: 0,
        models_filter: String::new(),
        models_selected: 0,
        account_summary: String::new(),
        notice: None,
    }
}

fn catalog(count: usize) -> Catalog {
    Catalog {
        providers: (0..count).map(provider).collect(),
        fetched_at: 0,
        stale: true,
    }
}

#[tokio::test]
async fn pending_load_allows_filtering_then_shows_error_collapsed() {
    let (send, recv) = tokio::sync::oneshot::channel::<()>();
    let mut state = state();
    state.third_party = Section::Loading(tokio::spawn(async move {
        recv.await?;
        bail!("catalog unavailable")
    }));
    assert!(state.third_party.header().contains("Fetching models.dev…"));
    assert!(!state.third_party.finish_if_ready(&[]).await);
    handle_paste(&mut state, "Vendor");
    send.send(()).unwrap();
    tokio::time::timeout(Duration::from_secs(1), async {
        while !state.third_party.finish_if_ready(&[]).await {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(state.filter, "Vendor");
    assert!(state.third_party.header().contains("catalog unavailable"));
    assert!(state.third_party.page("").is_none());
}

#[tokio::test]
async fn closing_pending_section_cancels_load() {
    let (mut send, recv) = tokio::sync::oneshot::channel::<()>();
    let mut section = Section::Loading(tokio::spawn(async move {
        recv.await?;
        Ok(catalog(1))
    }));
    let dir = tempfile::tempdir().unwrap();
    section.toggle(&RuntimePaths::new(dir.path().into()).unwrap());
    tokio::time::timeout(Duration::from_secs(1), send.closed())
        .await
        .unwrap();
    assert!(matches!(section, Section::Closed));
}

#[test]
fn header_follows_gemini_and_expansion_excludes_preset_and_connected_ids_and_hosts() {
    let mut state = state();
    let mut connected = config::provider_template("chat");
    connected.id = "service 2".into();
    connected.base_url = "http://node-3.example:99/models".into();
    state.providers.push(connected);
    let items = state.overview_items();
    assert!(
        matches!(items.as_slice(), [.., OverviewItem::Preset(p), OverviewItem::CatalogHeader] if p.id == "google")
    );
    let mut data = catalog(5);
    data.providers[0].id = "OpenAI".into();
    data.providers[1].base_url = "https://moark.com/other".into();
    state.third_party = Section::from_result(Ok(data), &state.providers);
    assert!(
        matches!(state.overview_items().as_slice(), [.., OverviewItem::CatalogHeader, OverviewItem::CatalogEntry(e)] if e.provider.id == "Service 4")
    );
    assert!(state.third_party.header().contains("cached 1970-01-01"));
    let dir = tempfile::tempdir().unwrap();
    state
        .third_party
        .toggle(&RuntimePaths::new(dir.path().into()).unwrap());
    assert!(matches!(
        state.overview_items().last(),
        Some(OverviewItem::CatalogHeader)
    ));
}

#[test]
fn page_keys_stop_at_bounds_and_filter_before_paging() {
    let mut state = state();
    state.third_party = Section::from_result(Ok(catalog(19)), &[]);
    let check = |s: &PanelState, n, total, len| {
        let p = s.third_party.page(&s.filter).unwrap();
        assert_eq!((p.number, p.total, p.rows.len()), (n, total, len));
    };
    for (key, n, len) in [
        (KeyCode::Left, 1, 8),
        (KeyCode::Right, 2, 8),
        (KeyCode::Right, 3, 3),
        (KeyCode::Right, 3, 3),
        (KeyCode::Left, 2, 8),
    ] {
        state.turn_catalog_page(key);
        check(&state, n, 3, len);
    }
    assert!(
        matches!(state.overview_items()[state.selected], OverviewItem::CatalogEntry(e) if e.provider.name == "Vendor 08")
    );
    handle_paste(&mut state, "SERVICE 1");
    check(&state, 1, 2, 8);
    state.turn_catalog_page(KeyCode::Right);
    check(&state, 2, 2, 2);
    for q in ["Vendor 08", "node-8.example"] {
        state.filter = q.into();
        check(&state, 1, 1, 1);
    }
    state.filter = "missing".into();
    check(&state, 1, 1, 0);
    let (lines, _, _) = render(&state, 38, 8);
    assert!(lines.len() <= 8);
    assert!(lines.last().unwrap().0.contains("Page 1/1 · No matching"));
}

#[test]
fn catalog_form_maps_wire_id_key_and_reviewable_model_limits() {
    for wire in [
        Wire::OpenaiResponses,
        Wire::AnthropicMessages,
        Wire::GoogleGenerativeAi,
        Wire::OpenaiCompletions,
    ] {
        let mut p = provider(9);
        p.protocol = wire;
        let entry = Entry {
            provider: p,
            host: "node-9.example".into(),
        };
        let View::ConnectionForm(form) = entry.form() else {
            panic!()
        };
        assert_eq!(form.field, FormField::Key);
        let d = form.draft;
        assert_eq!(d.resolved_id(), "service-9");
        assert_eq!(d.name, "Vendor 09");
        assert_eq!(d.normalized_url().unwrap(), "https://node-9.example/v1");
        assert_eq!(d.protocol.code(), wire.provider_type());
        assert_eq!(d.effective_wire_protocol(), wire.wire_protocol());
        assert!(d.key_input.is_empty() && d.key_hint.as_ref().unwrap().contains("VENDOR_API_KEY"));
        let mut state = state();
        state.view = d.catalog_review().unwrap();
        handle_fetched_models_key(&mut state, KeyCode::Enter, false).unwrap();
        let View::ModelConfirm(c) = state.view else {
            panic!()
        };
        assert_eq!(c.model_id, "chat");
        assert_eq!(c.parsed_context().unwrap(), Some(128000));
        assert_eq!(c.parsed_max_output().unwrap(), Some(8192));
        assert_eq!(c.sees_images, Some(true));
    }
}
