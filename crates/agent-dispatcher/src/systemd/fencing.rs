//! The mask is retained, not a sample of absence. systemd259's
//! transient_unit_from_message rejects a masked unit via unit_is_pristine.
use super::*;
use std::os::unix::fs::{DirBuilderExt, symlink};

fn mask_path(job: &Job) -> PathBuf {
    PathBuf::from(format!(
        "/run/user/{}/systemd/user/{}",
        unsafe { libc::geteuid() },
        job.unit
    ))
}

fn unit_properties(job: &Job) -> Result<BTreeMap<String, String>> {
    let output = control("/usr/bin/systemctl", &[
        "--user".into(), "--no-ask-password".into(), "show".into(), job.unit.clone(),
        "--property=LoadState,UnitFileState,FragmentPath,Transient,Description,ActiveState,MainPID,ControlGroup,Job,ExecStart".into(),
    ], 5)?;
    ensure!(
        output.status.success(),
        "cannot acknowledge exact unit fence"
    );
    properties(&output.stdout)
}

fn version() -> Result<()> {
    let output = control(
        "/usr/bin/systemctl",
        &[
            "--user".into(),
            "--no-ask-password".into(),
            "show".into(),
            "--property=Version".into(),
        ],
        5,
    )?;
    ensure!(output.status.success(), "manager version query failed");
    let props = properties(&output.stdout)?;
    let major: String = property(&props, "Version")?
        .chars()
        .take_while(char::is_ascii_digit)
        .collect();
    ensure!(
        major == "259",
        "name fencing requires reviewed systemd259 semantics"
    );
    Ok(())
}

fn verify_mask_file(job: &Job) -> Result<()> {
    let mask = mask_path(job);
    store::safe_path(mask.parent().context("mask directory missing")?)?;
    let metadata = fs::symlink_metadata(&mask)?;
    ensure!(
        metadata.file_type().is_symlink()
            && metadata.uid() == unsafe { libc::geteuid() }
            && fs::read_link(&mask)? == Path::new("/dev/null"),
        "exact runtime mask missing or foreign"
    );
    Ok(())
}

pub(super) fn verify(registry: &Registry, job: &Job) -> Result<()> {
    ensure!(
        job.unit == registry.unit(job.id) && job.launch_recovery.is_some(),
        "no durable name fence intent"
    );
    version()?;
    verify_mask_file(job)?;
    let p = unit_properties(job)?;
    ensure!(
        property(&p, "LoadState")? == "masked"
            && property(&p, "UnitFileState")? == "masked-runtime"
            && property(&p, "Transient")? == "no"
            && property(&p, "MainPID")? == "0"
            && property(&p, "ControlGroup")?.is_empty()
            && matches!(property(&p, "Job")?, "" | "0")
            // A masked name is a generic Unit: systemd omits Service.ExecStart.
            // A present service command must still be empty.
            && p.get("ExecStart").is_none_or(String::is_empty),
        "manager has not acknowledged a quiescent retained mask"
    );
    let fragment = property(&p, "FragmentPath")?;
    ensure!(
        fragment == "/dev/null"
            || fragment == mask_path(job).to_str().context("invalid mask path")?,
        "manager mask fragment mismatch"
    );
    verify_mask_file(job)?;
    Ok(())
}

pub(super) fn install(path: &Path, registry: &Registry, job: &Job) -> Result<()> {
    ensure!(
        job.unit == registry.unit(job.id) && job.launch_recovery.is_some(),
        "fencing requires durable revocation"
    );
    version()?;
    let p = unit_properties(job)?;
    match property(&p, "LoadState")? {
        "not-found" | "masked" => {}
        "loaded" => {
            // A delayed original request won the race. Stop only its exact
            // namespace-owned unit; never overwrite/adopt a foreign unit.
            ensure!(
                property(&p, "Description")? == registry.owner(job.id),
                "foreign unit appeared during fencing"
            );
            let group = property(&p, "ControlGroup")?;
            ensure!(
                group.is_empty() || job.cgroup.as_deref() == Some(group),
                "racing unit cgroup mismatch"
            );
            ensure!(
                property(&p, "MainPID")? == "0" || !group.is_empty(),
                "racing process omitted cgroup identity"
            );
            Systemd.stop(&job.unit)?;
            quiescent(path, job)?;
            let output = control(
                "/usr/bin/systemctl",
                &[
                    "--user".into(),
                    "--no-ask-password".into(),
                    "reset-failed".into(),
                    job.unit.clone(),
                ],
                5,
            )?;
            ensure!(
                output.status.success(),
                "exact stopped transient unit could not be released"
            );
        }
        _ => bail!("unit load state is uncertain; reservation retained"),
    }
    let mask = mask_path(job);
    let runtime = PathBuf::from(format!("/run/user/{}", unsafe { libc::geteuid() }));
    store::safe_path(&runtime)?;
    for dir in [
        runtime.clone(),
        runtime.join("systemd"),
        runtime.join("systemd/user"),
    ] {
        if dir != runtime {
            match fs::DirBuilder::new().mode(0o700).create(&dir) {
                Ok(()) => {}
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
                Err(e) => return Err(e.into()),
            }
        }
        let m = fs::symlink_metadata(&dir)?;
        ensure!(
            m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o022 == 0,
            "runtime unit directory is not exclusively user controlled"
        );
    }
    match symlink("/dev/null", &mask) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => verify_mask_file(job)?,
        Err(e) => return Err(e.into()),
    }
    // Never remove this mask on failure, completion or subsequent recovery.
    fs::File::open(mask.parent().context("mask parent missing")?)?.sync_all()?;
    let output = control(
        "/usr/bin/systemctl",
        &[
            "--user".into(),
            "--no-ask-password".into(),
            "daemon-reload".into(),
        ],
        10,
    )?;
    ensure!(
        output.status.success(),
        "manager reload outcome uncertain; reservation retained"
    );
    verify(registry, job)
}

fn exact_worker(argv: &[String], path: &Path, job: &Job) -> bool {
    let launch = argv
        .first()
        .is_some_and(|a| Path::new(a).file_name().is_some_and(|n| n == "systemd-run"))
        && (argv.iter().any(|a| a == &format!("--unit={}", job.unit))
            || argv
                .windows(2)
                .any(|a| a[0] == "--unit" && a[1] == job.unit));
    let worker = argv
        .windows(2)
        .any(|a| a[0] == "--state-dir" && Path::new(&a[1]) == path)
        && argv
            .windows(2)
            .any(|a| a[0] == "__exec" && a[1] == job.id.to_string());
    launch || worker || argv == job.spec.argv.as_slice()
}

pub(super) fn quiescent(path: &Path, job: &Job) -> Result<()> {
    let saved_group = job
        .cgroup
        .as_deref()
        .context("missing saved launch cgroup")?;
    ensure!(
        !cgroup_path(saved_group)?.try_exists()?,
        "exact launch cgroup still exists; reservation retained"
    );
    for entry in fs::read_dir("/proc")? {
        let entry = entry?;
        if !entry
            .file_name()
            .as_encoded_bytes()
            .iter()
            .all(u8::is_ascii_digit)
        {
            continue;
        }
        let inspect = || -> Result<()> {
            if fs::metadata(entry.path())?.uid() != unsafe { libc::geteuid() } {
                return Ok(());
            }
            let group = fs::read_to_string(entry.path().join("cgroup"))?;
            if let Some(own) = group.lines().find_map(|l| l.strip_prefix("0::")) {
                ensure!(
                    own != saved_group && !own.starts_with(&format!("{saved_group}/")),
                    "owned descendant process remains"
                );
            }
            let bytes = fs::read(entry.path().join("cmdline"))?;
            let argv: Vec<String> = bytes
                .split(|b| *b == 0)
                .filter(|a| !a.is_empty())
                .map(|a| String::from_utf8_lossy(a).into_owned())
                .collect();
            ensure!(
                !exact_worker(&argv, path, job),
                "original launch client or worker still exists"
            );
            Ok(())
        };
        if let Err(error) = inspect() {
            if error
                .downcast_ref::<std::io::Error>()
                .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)
            {
                continue;
            }
            return Err(error).context("process quiescence could not be proved");
        }
    }
    ensure!(
        !cgroup_path(saved_group)?.try_exists()?,
        "launch cgroup appeared during quiescence check"
    );
    Ok(())
}
