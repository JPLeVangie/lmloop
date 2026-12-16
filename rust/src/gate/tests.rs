use super::*;

#[test]
fn parent_binding_survives_exec() {
    // Linux ties PDEATHSIG to the spawning thread. spawn() returns after exec.
    let mut child = thread::spawn(|| {
        let mut cmd = Command::new("/bin/sleep");
        bind_to_parent(&mut cmd);
        cmd.arg("5").spawn().unwrap()
    })
    .join()
    .unwrap();
    assert_eq!(child.wait().unwrap().signal(), Some(libc::SIGKILL));
}

#[test]
fn refuses_reparented_child_and_kills_armed_child() {
    for before_registration in [true, false] {
        // Fork an isolated subreaper; never change the test harness's reaping.
        // After fork these branches use only syscalls and the pre_exec hook.
        unsafe {
            let supervisor = libc::fork();
            assert!(supervisor >= 0);
            if supervisor == 0 {
                libc::alarm(5);
                if libc::prctl(libc::PR_SET_CHILD_SUBREAPER, 1) != 0 {
                    libc::_exit(10);
                }
                let (mut gate, mut info, mut ready) = ([0; 2], [0; 2], [0; 2]);
                if libc::pipe(gate.as_mut_ptr()) != 0
                    || libc::pipe(info.as_mut_ptr()) != 0
                    || libc::pipe(ready.as_mut_ptr()) != 0
                {
                    libc::_exit(11);
                }
                let owner = libc::fork();
                if owner < 0 {
                    libc::_exit(12);
                }
                if owner == 0 {
                    libc::alarm(4);
                    let expected = libc::getpid();
                    let child = libc::fork();
                    if child < 0 {
                        libc::_exit(13);
                    }
                    if child == 0 {
                        libc::alarm(3);
                        let mut byte = 0u8;
                        if before_registration {
                            libc::read(gate[0], (&mut byte as *mut u8).cast(), 1);
                            let rejected = arm_parent_death(expected)
                                .is_err_and(|e| e.raw_os_error() == Some(libc::ESRCH));
                            libc::_exit(if rejected { 0 } else { 14 });
                        }
                        if arm_parent_death(expected).is_err() {
                            libc::_exit(15);
                        }
                        libc::write(ready[1], (&byte as *const u8).cast(), 1);
                        loop {
                            libc::pause();
                        }
                    }
                    libc::write(
                        info[1],
                        (&child as *const libc::pid_t).cast(),
                        std::mem::size_of_val(&child),
                    );
                    if !before_registration {
                        let mut byte = 0u8;
                        libc::read(gate[0], (&mut byte as *mut u8).cast(), 1);
                    }
                    libc::_exit(0);
                }
                let mut child: libc::pid_t = 0;
                if libc::read(
                    info[0],
                    (&mut child as *mut libc::pid_t).cast(),
                    std::mem::size_of_val(&child),
                ) != std::mem::size_of_val(&child) as isize
                {
                    libc::_exit(16);
                }
                let mut byte = 0u8;
                let mut status = 0;
                if !before_registration {
                    libc::read(ready[0], (&mut byte as *mut u8).cast(), 1);
                    libc::write(gate[1], (&byte as *const u8).cast(), 1);
                }
                if libc::waitpid(owner, &mut status, 0) != owner || status != 0 {
                    libc::_exit(17);
                }
                if before_registration {
                    // Owner is reaped: the child is now parented to THIS non-init subreaper.
                    libc::write(gate[1], (&byte as *const u8).cast(), 1);
                }
                if libc::waitpid(child, &mut status, 0) != child {
                    libc::_exit(18);
                }
                let passed = if before_registration {
                    libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0
                } else {
                    libc::WIFSIGNALED(status) && libc::WTERMSIG(status) == libc::SIGKILL
                };
                libc::_exit(if passed { 0 } else { 19 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(supervisor, &mut status, 0), supervisor);
            assert_eq!(status, 0, "before_registration={before_registration}");
        }
    }
}
