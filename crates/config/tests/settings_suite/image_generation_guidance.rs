#[test]
fn ac14_overlays_guide_materials_html_discretion_and_delegation() {
    let visual = include_str!("../../assets/presets/category-visual.md");
    let conversation = include_str!("../../assets/presets/category-conversation.md");
    for overlay in [visual, conversation] {
        for term in [
            "generate_image",
            "variant",
            "相対パス",
            "render_artifact",
            "HTML",
            "UI モックの代わりにしない",
            "参考",
            "$TMPDIR",
            "reference_image_paths",
            "OpenAI",
        ] {
            assert!(overlay.contains(term), "missing {term}");
        }
    }
    assert!(conversation.contains("Orchestrator"));
    assert!(conversation.contains("visual Worker"));
    assert!(conversation.contains("委譲"));
}

#[test]
fn ac14_documented_image_chain_config_loads() {
    let document = std::fs::read_to_string(
        std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR"))
            .join("../../docs/image-generation.md"),
    )
    .expect("image generation guide");
    let toml = document
        .split("```toml\n")
        .nth(1)
        .unwrap()
        .split("```")
        .next()
        .unwrap();
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("config.toml"),
        format!("version = 3\n{toml}"),
    )
    .unwrap();
    let config = config::Config::load_strict(&config::LoadOptions {
        user_config_dir: Some(dir.path().into()),
        read_env: false,
        ..Default::default()
    })
    .unwrap();
    let chain = config.agents.image_generator_chain();
    assert!(!chain.is_empty());
    for entry in chain {
        assert_eq!(
            config.routing.routes[entry.route.as_str()][0].kind(&config.providers),
            Some(config::ModelKind::ImageGeneration)
        );
    }
}
