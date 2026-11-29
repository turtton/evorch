//! Native self-description fixture for the public restart coordinator.

fn main() -> std::io::Result<()> {
    assert_eq!(
        std::env::args_os().skip(1).collect::<Vec<_>>(),
        ["--describe-handoff"]
    );
    let description = std::env::current_exe()?.with_extension("json");
    print!("{}", std::fs::read_to_string(description)?);
    Ok(())
}
