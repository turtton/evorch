use super::*;
use crate::appcontainer::{Invocation, Session};
use std::{
    fs,
    io::{Read, Write},
    num::NonZeroU32,
    path::Path,
    time::Duration,
};

fn active(cap: &Cap) -> u32 {
    let mut info = JOBOBJECT_BASIC_ACCOUNTING_INFORMATION::default();
    // SAFETY: the shared Job and output buffer remain valid for the query.
    let result = unsafe {
        QueryInformationJobObject(
            cap.job.as_raw_handle(),
            JobObjectBasicAccountingInformation,
            (&raw mut info).cast(),
            size_of_val(&info) as u32,
            null_mut(),
        )
    };
    assert_ne!(result, 0, "{}", io::Error::last_os_error());
    info.ActiveProcesses
}

#[test]
fn nested_caps_cover_the_whole_pipeline_and_terminal_without_sharing_termination() {
    // Use fixed fractions even on a single-core test runner. Windows reports
    // actual limits on creation and aggregate membership while suspended.
    let global = CpuQuota::new(NonZeroU32::new(2).unwrap(), 4, true).unwrap();
    let limited = global.project(NonZeroU32::MIN).unwrap();
    let project = limited.project.as_ref().unwrap();
    assert!(limited.inherited());
    assert_eq!((global.global.rate, project.rate), (5000, 5000));
    let independent = CpuQuota::global(NonZeroU32::MIN).unwrap();
    let base = tempfile::tempdir().unwrap();
    let root = base.path().join("workspace");
    fs::create_dir(&root).unwrap();
    let id = crate::identity(&crate::relative::open_root(&root).unwrap()).unwrap();
    let prepare = |name: &str, command: &str, quota| {
        let parent = base.path().join(name);
        crate::create_private(&parent).unwrap();
        Session::prepare(
            &parent,
            &root,
            id,
            Path::new(""),
            Invocation::parse(command.into()).unwrap(),
            Some(quota),
            &mut || Ok(()),
        )
        .unwrap()
    };
    let mut pipeline = prepare(
        "pipeline",
        "findstr word | sort | findstr /i WORD | sort",
        limited.clone(),
    );
    let pipes = pipeline.start().unwrap();
    let mut terminal = prepare("terminal", "set /p var=", limited.clone());
    let (group, master) = terminal.start_terminal(80, 24).unwrap();
    let mut another = prepare("other", "set /p msg=&&set msg", global.clone());
    let mut other = another.start().unwrap();
    assert_eq!(active(&global.global), 6);
    assert_eq!(active(project), 5);
    assert_eq!(active(&independent.global), 0);
    pipeline.resume().unwrap();
    terminal.resume().unwrap();
    another.resume().unwrap();
    pipes.group.terminate();
    pipeline.retire().unwrap().cleanup.unwrap();
    assert_eq!((active(&global.global), active(project)), (2, 1));
    assert!(group.leader().is_some());
    group.terminate();
    terminal.retire().unwrap().cleanup.unwrap();
    drop(master);
    assert_eq!((active(&global.global), active(project)), (1, 0));
    other.input.write_all(b"alive\r\n").unwrap();
    drop(other.input);
    assert_eq!(another.wait(Duration::from_secs(15)).unwrap(), 0);
    let mut text = String::new();
    other.output.read_to_string(&mut text).unwrap();
    assert!(text.contains("msg=alive"));
    another.retire().unwrap().cleanup.unwrap();
    assert_eq!(active(&global.global), 0);
    eprintln!(
        "LPAC CPU verified six processes in the global Job and five in one narrower project, including ConPTY"
    );
}
