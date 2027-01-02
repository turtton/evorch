use super::*;

fn parse(text: &str) -> Result<EvalCandidate, String> {
    let overlay: toml::Value = toml::from_str(text).unwrap();
    resolve(&overlay[SECTION])
}

fn refused(text: &str) -> String {
    parse(text).unwrap_err()
}

#[test]
fn inline_prompts_of_existing_roles_and_categories_are_taken() {
    // Given: every role key and every registered category.
    let roles: String = PROMPT_ROLE_KEYS
        .iter()
        .map(|role| format!("[eval_candidate.roles.{role}]\nprompt = \"{role} body\"\n"))
        .collect();
    let categories: String = CategoryId::ALL
        .iter()
        .map(|category| {
            format!("[eval_candidate.categories.{category}]\nprompt = \"{category} body\"\n")
        })
        .collect();

    // When: the section is resolved.
    let candidate = parse(&format!("{roles}{categories}")).unwrap();

    // Then: each holds its text, recorded as inline.
    assert_eq!(candidate.prompts.roles.len(), PROMPT_ROLE_KEYS.len());
    assert_eq!(candidate.prompts.categories.len(), CategoryId::ALL.len());
    let worker = &candidate.prompts.roles["worker"];
    assert_eq!(worker.text, "worker body");
    assert_eq!(worker.source, PromptSource::Inline);
    assert_eq!(
        worker.sha256,
        storage::eval_sample::sha256_hex(b"worker body")
    );
}

#[test]
fn unknown_roles_and_categories_are_refused_with_the_existing_names() {
    let role = refused("[eval_candidate.roles.helper]\nprompt = \"x\"\n");
    assert!(
        role.contains("unknown role `helper`")
            && role.contains("web_researcher")
            && role.contains("adding roles is not supported by this build yet"),
        "{role}"
    );
    let category = refused("[eval_candidate.categories.helper]\nprompt = \"x\"\n");
    assert!(
        category.contains("unknown category `helper`")
            && category.contains("module-fix")
            && category.contains("adding categories is not supported by this build yet"),
        "{category}"
    );
}

#[test]
fn keys_this_build_does_not_support_are_named() {
    for (text, path) in [
        ("[eval_candidate]\ntools = []\n", "eval_candidate.tools"),
        (
            "[eval_candidate]\nremove_roles = [\"planner\"]\n",
            "eval_candidate.remove_roles",
        ),
        (
            "[eval_candidate]\ndelegate_targets = []\n",
            "eval_candidate.delegate_targets",
        ),
        (
            "[eval_candidate.roles.worker]\nprompt = \"x\"\nenable = true\n",
            "eval_candidate.roles.worker.enable",
        ),
        (
            "[eval_candidate.categories.quick]\nbase = \"wide\"\n",
            "eval_candidate.categories.quick.base",
        ),
        (
            "[eval_candidate.roles.worker]\nprompt_file = \"worker.md\"\n",
            "eval_candidate.roles.worker.prompt_file",
        ),
    ] {
        let error = refused(text);
        assert!(
            error.starts_with(&format!("`{path}` is not supported by this build yet")),
            "{error}"
        );
    }
}

#[test]
fn a_prompt_is_one_string_of_at_most_a_preset_files_size() {
    let both = refused("[eval_candidate.roles.worker]\nprompt = \"x\"\nprompt_file = \"x.md\"\n");
    assert!(
        both.contains("sets both `prompt` and `prompt_file`"),
        "{both}"
    );
    let neither = refused("[eval_candidate.roles.worker]\n");
    assert!(neither.contains("needs `prompt`"), "{neither}");
    let wrong = refused("[eval_candidate.roles.worker]\nprompt = 1\n");
    assert!(wrong.contains("must be a string"), "{wrong}");
    let table = refused("eval_candidate = 1\n");
    assert!(table.contains("must be a table"), "{table}");
    let large = refused(&format!(
        "[eval_candidate.roles.worker]\nprompt = \"{}\"\n",
        "x".repeat(64 * 1024 + 1)
    ));
    assert!(large.contains("too large"), "{large}");
}
