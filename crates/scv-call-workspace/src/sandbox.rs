use super::{Error, Workspace};
use regex::Regex;
use std::{
    path::{Component, Path, PathBuf},
    sync::LazyLock,
};

#[derive(Debug, Clone)]
pub struct SandboxPolicy {
    pub temp_dir: PathBuf,
    pub cache_dir: PathBuf,
}

pub fn boundary_denials(output: &str, root: &Path) -> Vec<String> {
    static PATH: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r#"(?:^|[\s:=({\[])(?:"(/[^"]*)"|'(/[^']*)'|‘(/[^’]*)’|(/[^\s:'"‘’)\]}]*))"#)
            .unwrap()
    });
    let mut denied = Vec::new();
    for line in output
        .lines()
        .filter(|line| line.contains("Permission denied"))
    {
        for captures in PATH.captures_iter(line) {
            let Some(path) = captures.iter().skip(1).flatten().next() else {
                continue;
            };
            let path = path.as_str();
            let mut clean = PathBuf::new();
            for component in Path::new(path).components() {
                if component == Component::ParentDir {
                    clean.pop();
                } else {
                    clean.push(component);
                }
            }
            if !clean.starts_with(root) && !denied.iter().any(|p| p == path) {
                denied.push(path.to_owned());
                if denied.len() == 5 {
                    return denied;
                }
            }
        }
    }
    denied
}

#[cfg(not(target_os = "linux"))]
pub fn apply(_: &Workspace, _: &SandboxPolicy, _: &mut std::process::Command) -> Result<(), Error> {
    Err(Error::SandboxUnavailable("Landlock requires Linux".into()))
}

/// Create the policy's temp dir (with its `.gitignore`) inside the
/// workspace and return its path.
#[cfg(not(target_os = "linux"))]
pub(crate) fn prepare_temp(_: &Workspace, _: &SandboxPolicy) -> Result<PathBuf, Error> {
    Err(Error::SandboxUnavailable("Landlock requires Linux".into()))
}

#[cfg(target_os = "linux")]
pub(crate) fn prepare_temp(
    workspace: &Workspace,
    policy: &SandboxPolicy,
) -> Result<PathBuf, Error> {
    linux::prepare_dir(workspace, &policy.temp_dir)
}

#[cfg(target_os = "linux")]
pub use linux::apply;

#[cfg(target_os = "linux")]
mod linux {
    use super::{Error, Path, PathBuf, SandboxPolicy, Workspace};
    use landlock::{
        ABI, Access, AccessFs, AccessNet, CompatLevel, Compatible, NetPort, PathBeneath, PathFd,
        PathFdError, Ruleset, RulesetAttr, RulesetCreated, RulesetCreatedAttr, RulesetStatus,
        Scope,
    };
    use std::{
        env,
        ffi::OsStr,
        fs::File,
        io::{self, ErrorKind, Write},
        os::unix::process::CommandExt,
        process::Command,
    };

    pub(super) fn prepare_dir(workspace: &Workspace, path: &Path) -> Result<PathBuf, Error> {
        let rel = path.strip_prefix(workspace.root()).unwrap_or(path);
        let rel = rel
            .to_str()
            .ok_or_else(|| Error::Invalid("non-UTF-8 sandbox directory".into()))?;
        let clean = crate::relative(rel)?;
        let top = clean
            .iter()
            .next()
            .and_then(OsStr::to_str)
            .ok_or_else(|| Error::Invalid("empty sandbox directory".into()))?;
        workspace.create_parent_dirs(&[rel.to_owned()], &mut Vec::new())?;
        let ignore = workspace.target(&format!("{top}/.gitignore"))?;
        match File::create_new(&ignore.path) {
            Ok(mut file) => file.write_all(b"*\n")?,
            Err(err) if err.kind() == ErrorKind::AlreadyExists => {
                if !ignore.path.symlink_metadata()?.is_file() {
                    return Err(Error::Invalid("invalid sandbox .gitignore".into()));
                }
            }
            Err(err) => return Err(err.into()),
        }
        Ok(workspace.root().join(clean))
    }

    fn tool_home(name: &str, default: &str) -> Option<PathBuf> {
        env::var_os(name)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .or_else(|| env::home_dir().map(|home| home.join(default)))
    }

    fn unavailable(err: impl std::fmt::Display) -> Error {
        Error::SandboxUnavailable(err.to_string())
    }

    pub fn apply(
        workspace: &Workspace,
        policy: &SandboxPolicy,
        process: &mut Command,
    ) -> Result<(), Error> {
        let all = AccessFs::from_all(ABI::V10);
        let read = AccessFs::from_read(ABI::V10);
        let mut rules = Ruleset::default()
            .set_compatibility(CompatLevel::HardRequirement)
            .handle_access(AccessFs::from_all(ABI::V2))
            .map_err(|err| unavailable(format!("Landlock ABI 2 or newer required: {err}")))?
            // TCP (ABI 4+, required): local daemons listen on loopback ports
            // (browser debugging ports, databases, the scv-call server), so
            // only outbound HTTP(S) is allowed and nothing may bind.
            .handle_access(AccessNet::BindTcp | AccessNet::ConnectTcp)
            .map_err(|err| unavailable(format!("Landlock ABI 4 or newer required: {err}")))?
            .set_compatibility(CompatLevel::BestEffort)
            .handle_access(all)
            // ABI 6+: no abstract Unix sockets or signals to processes outside
            // the sandbox (best effort on older kernels; the seccomp filter
            // below covers Unix sockets everywhere).
            .and_then(|builder| builder.scope(Scope::AbstractUnixSocket | Scope::Signal))
            .and_then(|builder| builder.create())
            .and_then(|rules| rules.add_rule(PathBeneath::new(&workspace.directory, all)))
            .and_then(|rules| rules.add_rule(NetPort::new(443, AccessNet::ConnectTcp)))
            .and_then(|rules| rules.add_rule(NetPort::new(80, AccessNet::ConnectTcp)))
            .map_err(unavailable)?;

        let cargo_bin = tool_home("CARGO_HOME", ".cargo").map(|home| home.join("bin"));
        let tools = [
            tool_home("RUSTUP_HOME", ".rustup"),
            cargo_bin.clone(),
            tool_home("NVM_DIR", ".nvm"),
        ];
        let system = [
            "/usr", "/bin", "/sbin", "/lib", "/lib64", "/etc", "/opt", "/proc",
        ];
        let device = AccessFs::ReadFile | AccessFs::Execute;
        let special = [
            ("/sys", AccessFs::ReadFile | AccessFs::ReadDir),
            (
                "/dev/null",
                device | AccessFs::WriteFile | AccessFs::Truncate,
            ),
            ("/dev/zero", device),
            ("/dev/urandom", device),
            ("/dev/tty", device),
        ];
        // Name resolution: /etc/resolv.conf is often a symlink out of /etc
        // (WSL: /mnt/wsl, systemd-resolved: /run/systemd/resolve).
        let resolv = std::fs::canonicalize("/etc/resolv.conf")
            .ok()
            .filter(|path| !path.starts_with("/etc"));
        let readonly = system
            .into_iter()
            .map(Path::new)
            .chain(tools.iter().flatten().map(PathBuf::as_path))
            .chain(resolv.as_deref())
            .map(|path| (path, read));
        let special = special.map(|(path, access)| (Path::new(path), access));
        for (path, access) in readonly.chain(special) {
            let fd = match PathFd::new(path) {
                Ok(fd) => fd,
                Err(PathFdError::OpenCall { source, .. })
                    if source.kind() == ErrorKind::NotFound =>
                {
                    continue;
                }
                Err(err) => return Err(unavailable(err)),
            };
            rules = rules
                .add_rule(PathBeneath::new(fd, access))
                .map_err(unavailable)?;
        }

        let temp = prepare_dir(workspace, &policy.temp_dir)?;
        let cache = prepare_dir(workspace, &policy.cache_dir)?;
        let home = prepare_dir(workspace, &policy.cache_dir.join("home"))?;
        process
            .env("TMPDIR", temp)
            .env("CARGO_HOME", cache.join("cargo"))
            .env("npm_config_cache", cache.join("npm"))
            .env("XDG_CACHE_HOME", cache.join("xdg"))
            // The real home is outside the boundary; tools such as git treat an
            // unreadable ~/.gitconfig as fatal, so give the child its own home.
            .env("HOME", home);
        // Keep rustup on the owner's installed toolchains (read-only) rather
        // than the redirected home.
        if let Some(rustup) = &tools[0] {
            process.env("RUSTUP_HOME", rustup);
        }
        if let Some(bin) = cargo_bin
            && let Some((_, Some(path))) = process.get_envs().find(|(name, _)| *name == "PATH")
        {
            let path = env::join_paths(env::split_paths(path).chain([bin]))
                .map_err(|err| Error::Invalid(err.to_string()))?;
            process.env("PATH", path);
        }

        #[cfg(test)]
        if let Some(rule) = crate::run_tests::EXTRA_SANDBOX_RULE.take() {
            rules = rules.add_rule(rule).unwrap();
        }
        let mut rules = Some(rules);
        unsafe {
            process.pre_exec(move || {
                if let Some(Ok(status)) = rules.take().map(RulesetCreated::restrict_self)
                    && status.no_new_privs
                    && matches!(
                        status.ruleset,
                        RulesetStatus::FullyEnforced | RulesetStatus::PartiallyEnforced
                    )
                {
                    deny_unix_sockets()
                } else {
                    Err(io::Error::from_raw_os_error(nix::libc::EOPNOTSUPP))
                }
            });
        }
        Ok(())
    }

    /// Landlock does not mediate `connect()` to pathname Unix sockets, so a
    /// confined command could still reach the user D-Bus (which can start
    /// unconfined processes), the Docker socket or other local daemons.
    /// This seccomp filter allows `socket()` only for IPv4/IPv6 TCP or UDP and
    /// NETLINK_ROUTE; everything else (Unix, MPTCP, SCTP, raw, vsock, packet)
    /// fails with EACCES, as do io_uring and TCP Fast Open sends.
    /// `socketpair` stays allowed: it cannot reach anything outside.
    /// Allocation-free: it runs in `pre_exec` after `fork`.
    fn deny_unix_sockets() -> io::Result<()> {
        use nix::libc::{
            self, BPF_ABS, BPF_JEQ, BPF_JGE, BPF_JMP, BPF_JSET, BPF_K, BPF_LD, BPF_RET, BPF_W,
            sock_filter, sock_fprog,
        };
        #[cfg(target_arch = "x86_64")]
        const ARCH: u32 = 0xc000_003e; // AUDIT_ARCH_X86_64
        #[cfg(target_arch = "aarch64")]
        const ARCH: u32 = 0xc000_00b7; // AUDIT_ARCH_AARCH64
        #[cfg(not(any(target_arch = "x86_64", target_arch = "aarch64")))]
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
        #[cfg(any(target_arch = "x86_64", target_arch = "aarch64"))]
        {
            const fn stmt(code: u32, k: u32) -> sock_filter {
                sock_filter {
                    code: code as u16,
                    jt: 0,
                    jf: 0,
                    k,
                }
            }
            const fn jump(code: u32, k: u32, jt: u8, jf: u8) -> sock_filter {
                sock_filter {
                    code: code as u16,
                    jt,
                    jf,
                    k,
                }
            }
            const ALLOW: u32 = libc::SECCOMP_RET_ALLOW;
            const DENY: u32 = libc::SECCOMP_RET_ERRNO | libc::EACCES as u32;
            // seccomp_data: nr at 0, arch at 4, args[0] (low 32 bits, LE) at 16.
            const PROTO: u32 = 32; // args[2]
            const FLAGS3: u32 = 40; // args[3]
            let fastopen = libc::MSG_FASTOPEN as u32;
            // Indices are fixed; the jump offsets below are target - (index + 1).
            let filter = [
                /* 0 */ stmt(BPF_LD | BPF_W | BPF_ABS, 4),
                /* 1 */ jump(BPF_JMP | BPF_JEQ | BPF_K, ARCH, 1, 0),
                /* 2 */
                stmt(BPF_RET | BPF_K, DENY), // foreign ABI (e.g. i386 socketcall)
                /* 3 */ stmt(BPF_LD | BPF_W | BPF_ABS, 0),
                /* 4 */ jump(BPF_JMP | BPF_JGE | BPF_K, 0x4000_0000, 0, 1),
                /* 5 */ stmt(BPF_RET | BPF_K, DENY), // x32 syscall numbers
                // io_uring can open and connect sockets without socket(2).
                /* 6 */
                jump(
                    BPF_JMP | BPF_JEQ | BPF_K,
                    libc::SYS_io_uring_setup as u32,
                    7,
                    0,
                ),
                /* 7 */
                jump(
                    BPF_JMP | BPF_JEQ | BPF_K,
                    libc::SYS_io_uring_enter as u32,
                    6,
                    0,
                ),
                /* 8 */
                jump(
                    BPF_JMP | BPF_JEQ | BPF_K,
                    libc::SYS_io_uring_register as u32,
                    5,
                    0,
                ),
                /* 9 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_socket as u32, 5, 0),
                /* 10 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_sendto as u32, 17, 0),
                /* 11 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_sendmsg as u32, 18, 0),
                /* 12 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::SYS_sendmmsg as u32, 15, 0),
                /* 13 */ stmt(BPF_RET | BPF_K, ALLOW),
                /* 14 */ stmt(BPF_RET | BPF_K, DENY),
                // socket(): only IPv4/IPv6 TCP or UDP (Landlock governs TCP
                // ports; MPTCP, SCTP, raw, vsock, packet, Unix are refused),
                // plus NETLINK_ROUTE for getaddrinfo's interface probe.
                /* 15 */
                stmt(BPF_LD | BPF_W | BPF_ABS, 16),
                /* 16 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::AF_INET as u32, 3, 0),
                /* 17 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::AF_INET6 as u32, 2, 0),
                /* 18 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::AF_NETLINK as u32, 6, 0),
                /* 19 */ stmt(BPF_RET | BPF_K, DENY),
                /* 20 */ stmt(BPF_LD | BPF_W | BPF_ABS, PROTO),
                /* 21 */ jump(BPF_JMP | BPF_JEQ | BPF_K, 0, 11, 0),
                /* 22 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::IPPROTO_TCP as u32, 10, 0),
                /* 23 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::IPPROTO_UDP as u32, 9, 0),
                /* 24 */ stmt(BPF_RET | BPF_K, DENY),
                /* 25 */ stmt(BPF_LD | BPF_W | BPF_ABS, PROTO),
                /* 26 */ jump(BPF_JMP | BPF_JEQ | BPF_K, libc::NETLINK_ROUTE as u32, 6, 0),
                /* 27 */ stmt(BPF_RET | BPF_K, DENY),
                // TCP Fast Open connects inside sendto/sendmsg; refuse it so
                // every TCP connection goes through the Landlock-checked connect().
                /* 28 */
                stmt(BPF_LD | BPF_W | BPF_ABS, FLAGS3), // sendto, sendmmsg
                /* 29 */ jump(BPF_JMP | BPF_JSET | BPF_K, fastopen, 2, 3),
                /* 30 */ stmt(BPF_LD | BPF_W | BPF_ABS, PROTO), // sendmsg flags
                /* 31 */ jump(BPF_JMP | BPF_JSET | BPF_K, fastopen, 0, 1),
                /* 32 */ stmt(BPF_RET | BPF_K, DENY),
                /* 33 */ stmt(BPF_RET | BPF_K, ALLOW),
            ];
            let program = sock_fprog {
                len: filter.len() as u16,
                filter: filter.as_ptr().cast_mut(),
            };
            // no_new_privs is already set by Landlock's restrict_self.
            let rc = unsafe {
                libc::prctl(
                    libc::PR_SET_SECCOMP,
                    libc::SECCOMP_MODE_FILTER as libc::c_ulong,
                    &program as *const sock_fprog,
                )
            };
            if rc == 0 {
                Ok(())
            } else {
                Err(io::Error::last_os_error())
            }
        }
    }
}
