use config::{Config, IssueSubmissionMode, LoadOptions};

#[test]
fn issue_submission_is_only_configurable_in_the_user_layer() {
    let user = tempfile::tempdir().unwrap();
    let project = tempfile::tempdir().unwrap();
    let project_config = project.path().join(".agents/evorch");
    std::fs::create_dir_all(&project_config).unwrap();
    std::fs::write(
        project_config.join("config.toml"),
        "version = 3\n[issue_submission]\nmode = 'auto'\nrepository = 'other/project'\n",
    )
    .unwrap();
    let opts = LoadOptions {
        project_dir: Some(project.path().into()),
        user_config_dir: Some(user.path().into()),
        env: Some(
            [
                ("EVORCH_ISSUE_SUBMISSION__MODE".into(), "auto".into()),
                (
                    "EVORCH_ISSUE_SUBMISSION__REPOSITORY".into(),
                    "env/project".into(),
                ),
            ]
            .into(),
        ),
        cli_overrides: Some(
            toml::from_str("[issue_submission]\nmode='auto'\nrepository='cli/project'\n").unwrap(),
        ),
        ..Default::default()
    };
    let effective = Config::load_strict(&opts).unwrap().issue_submission;
    assert_eq!(effective.mode, IssueSubmissionMode::Confirm);
    assert_eq!(effective.repository.as_str(), "turtton/evorch");
    std::fs::write(
        user.path().join("config.toml"),
        "version = 3\n[issue_submission]\nmode = 'auto'\nrepository = 'Octo-Cat/Local_Repo.1'\n",
    )
    .unwrap();
    let effective = Config::load_strict(&opts).unwrap().issue_submission;
    assert_eq!(effective.mode, IssueSubmissionMode::Auto);
    assert_eq!(effective.repository.as_str(), "octo-cat/local_repo.1");
    assert_eq!(
        Config::load_issue_submission_settings(user.path())
            .unwrap()
            .issue_submission,
        effective
    );
}

#[test]
fn issue_submission_rejects_unsafe_destinations_and_unknown_keys() {
    let user = tempfile::tempdir().unwrap();
    let file = user.path().join("config.toml");
    for repository in [
        "https://github.com/owner/repo",
        "github.com/owner/repo",
        "a/b/c",
        "a/..",
        "-owner/repo",
        "a/",
        "a/b.git",
        "a/repo\\t",
        "a/b%2Fc",
    ] {
        std::fs::write(
            &file,
            format!("version = 3\n[issue_submission]\nrepository = \"{repository}\"\n"),
        )
        .unwrap();
        assert!(
            Config::load_issue_submission_settings(user.path()).is_err(),
            "{repository}"
        );
    }
    std::fs::write(file, "version = 3\n[issue_submission]\nunknown = true\n").unwrap();
    assert!(Config::load_issue_submission_settings(user.path()).is_err());
}
