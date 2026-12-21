use super::*;

fn state() -> InteractiveState {
    InteractiveState::with_history(
        HistoryStore::in_memory("busy-command-test", None),
        (100, 30),
    )
}

fn identity() -> ClientIdentity {
    ClientIdentity {
        model: "test-model".to_owned(),
        model_id: "test-model".to_owned(),
        usage: None,
        wire: crate::api::ProviderKind::Anthropic,
        profile: None,
        credential: CredentialStatus::ApiKey,
        account_route: false,
        effort: crate::api::EffortReport::Auto,
    }
}

#[test]
fn busy_status_command_mounts_the_real_status_panel() {
    let mut state = state();
    let mut handle = |request| match request {
        InteractiveRequest::RecordLocalCommand { .. } => {
            crate::async_host::immediate(Ok(InteractiveReply::Mode(None)))
        }
        InteractiveRequest::LoadStatus => {
            crate::async_host::immediate(Ok(InteractiveReply::Status {
                client: identity(),
                session: Some(("session-id".to_owned(), Some("Session".to_owned()))),
                connected_mcp: 0,
            }))
        }
        other => panic!("unexpected status request: {other:?}"),
    };
    drive_inline_command(
        &mut state,
        &mut handle,
        &mut InlineRenderer::new(io::stdout()),
        "/status".to_owned(),
        None,
        &[],
    )
    .unwrap();
    assert!(state.settings_dialog.is_some());
}

#[test]
fn busy_model_command_loads_the_model_picker() {
    let mut state = state();
    let mut handle = |request| match request {
        InteractiveRequest::RecordLocalCommand { .. } => {
            crate::async_host::immediate(Ok(InteractiveReply::Mode(None)))
        }
        InteractiveRequest::LoadModelPicker(_) => crate::async_host::immediate(Ok(
            InteractiveReply::ModelCatalog(model_picker::ModelPickerCatalog::default()),
        )),
        other => panic!("unexpected model request: {other:?}"),
    };
    drive_inline_command(
        &mut state,
        &mut handle,
        &mut InlineRenderer::new(io::stdout()),
        "/model".to_owned(),
        None,
        &[],
    )
    .unwrap();
    assert!(state.model_picker.is_some());
}

#[test]
fn busy_model_selection_reaches_the_full_model_host() {
    let mut state = state();
    let mut selected = false;
    let mut handle = |request| match request {
        InteractiveRequest::SelectModel(selection) => {
            selected = true;
            assert_eq!(selection.origin, ModelPickerOrigin::SlashCommand);
            crate::async_host::immediate(Ok(InteractiveReply::ModelSelected {
                client: identity(),
                notice: Some("Model updated".to_owned()),
            }))
        }
        other => panic!("unexpected model request: {other:?}"),
    };
    state.open_model_picker(
        ModelPickerCatalog::default(),
        ModelPickerOrigin::SlashCommand,
    );
    select_model(
        &mut state,
        &mut handle,
        ModelPickerSelection {
            origin: ModelPickerOrigin::SlashCommand,
            model: None,
            is_literal_model: false,
            provider_id: None,
            selected_effort: None,
        },
    )
    .unwrap();
    assert!(selected);
    assert!(state.model_picker.is_none());
    assert!(
        state
            .transcript
            .iter()
            .any(|entry| entry.text.contains("Model updated"))
    );
}

#[test]
fn busy_slash_suggestions_remain_available_before_submit() {
    let mut state = state();
    let mut index = file_suggestions::LiveFileIndex::new(|| {
        file_suggestions::FileIndex::scan(std::path::Path::new("."), &[])
    });
    for character in "/stat".chars() {
        state.apply(InputEvent::Char(character), Instant::now());
    }
    refresh_live_suggestions(
        &mut state,
        &|prefix| Ok(crate::slash::suggestions(prefix)?),
        &mut index,
    )
    .unwrap();
    assert!(!state.suggestions.is_empty());
    assert_eq!(
        state.apply(InputEvent::Submit, Instant::now()),
        InteractiveOutcome::Submit("/stats".to_owned())
    );
}
