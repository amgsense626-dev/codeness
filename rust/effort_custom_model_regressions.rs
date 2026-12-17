use super::*;

#[test]
fn custom_chat_defaults_to_standard_effort_and_preserves_toggle_override() {
    for (host, mode, standard) in [
        ("http://127.0.0.1", None, true),
        ("https://gateway.example.test", None, true),
        ("https://gateway.example.test", Some("toggle-only"), false),
        ("https://gateway.example.test", Some("standard"), true),
    ] {
        let _env =
            crate::env_guard::EnvGuard::set("CODENESS_CHAT_EFFORT_MODE", mode.unwrap_or_default());
        if mode.is_none() {
            unsafe { std::env::remove_var("CODENESS_CHAT_EFFORT_MODE") };
        }
        let settings = Settings {
            api_format: ApiFormat::Openai,
            provider: Some(ProviderKind::OpenAiChat),
            base_url: host.into(),
            model: "vendor/deployment".into(),
            max_tokens: None,
            api_key: "synthetic-effort-key".into(),
            bearer_auth: false,
            headers: Default::default(),
            config_dir: "nonexistent-effort-config".into(),
            state_dir: "nonexistent-effort-state".into(),
            data_dir: "nonexistent-effort-data".into(),
        };
        let client = ApiClient::new_for_provider(settings, ProviderKind::OpenAiChat).unwrap();
        assert_eq!(client.standard_effort(), standard, "{host}/{mode:?}");
        let options = RichOptions {
            reasoning_effort: Some("high".into()),
            thinking_mode: Some("adaptive".into()),
            ..Default::default()
        };
        let body = client
            .rich_request_body(&[RichMessage::user("test")], &options, false)
            .unwrap();
        assert_eq!(body["model"], "vendor/deployment");
        assert_eq!(body["reasoning_effort"], "high");
    }
}

#[test]
fn custom_anthropic_deployment_requests_128k_output_by_default() {
    let settings = Settings {
        api_format: ApiFormat::Anthropic,
        provider: Some(ProviderKind::Anthropic),
        base_url: "http://127.0.0.1".into(),
        model: "raccoon/sn-deepseek-v4-1-flash-1017".into(),
        max_tokens: None,
        api_key: "synthetic-effort-key".into(),
        bearer_auth: false,
        headers: Default::default(),
        config_dir: "nonexistent-effort-config".into(),
        state_dir: "nonexistent-effort-state".into(),
        data_dir: "nonexistent-effort-data".into(),
    };
    let client = ApiClient::new_for_provider(settings, ProviderKind::Anthropic).unwrap();
    let options = RichOptions {
        reasoning_effort: Some("max".into()),
        thinking_mode: Some("adaptive".into()),
        ..Default::default()
    };
    let body = client
        .rich_request_body(&[RichMessage::user("test")], &options, false)
        .unwrap();
    assert_eq!(body["max_tokens"], 128_000);
    assert_eq!(body["output_config"]["effort"], "max");
}
