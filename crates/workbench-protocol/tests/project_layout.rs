use workbench_protocol::ids::ProjectId;
use workbench_protocol::namespaces::WorkspaceCommand;
use workbench_protocol::namespaces::workspace::*;
use workbench_protocol::wire::Revision;

fn edit(categories: Vec<ProjectCategoryInput>, projects: usize) -> WorkspaceCommand {
    WorkspaceCommand::SetProjectLayout(SetProjectLayout {
        uncategorized: (0..projects)
            .map(|index| ProjectId::new(format!("p{index}")).unwrap())
            .collect(),
        categories,
        expected_revision: Revision(1),
    })
}

fn category(id: Option<&str>, name: &str) -> ProjectCategoryInput {
    ProjectCategoryInput {
        id: id.map(str::to_owned),
        name: name.to_owned(),
        projects: vec![],
    }
}

#[test]
fn a_layout_command_is_bounded_before_the_core_reads_it() {
    assert!(
        edit(vec![category(None, "Work")], MAX_LAYOUT_PROJECTS)
            .validate()
            .is_ok()
    );
    assert!(
        edit(vec![], MAX_LAYOUT_PROJECTS + 1).validate().is_err(),
        "projects over the limit"
    );
    let many = (0..=MAX_PROJECT_CATEGORIES)
        .map(|index| category(None, &format!("c{index}")))
        .collect();
    assert!(
        edit(many, 0).validate().is_err(),
        "categories over the limit"
    );
    assert!(edit(vec![category(None, "")], 0).validate().is_err());
    assert!(edit(vec![category(None, "a\nb")], 0).validate().is_err());
    let long = "x".repeat(MAX_CATEGORY_ID_BYTES + 1);
    assert!(
        edit(vec![category(Some(&long), "A")], 0)
            .validate()
            .is_err()
    );
}

#[test]
fn a_layout_change_does_not_grant_access() {
    assert!(!edit(vec![], 0).grants_access());
}
