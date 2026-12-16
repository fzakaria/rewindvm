//! `rewind build`: one build, as nix-daemon describes it, run in the VM
//! with its outputs copied back into the store.
//!
//! Nix hands a build to this command two ways. Its external-builders
//! setting starts the command in place of the Nix sandbox, for every
//! derivation whose `system` the setting names. Or a derivation's own
//! builder, running inside the Nix sandbox, writes the same description of
//! the derivation it wraps and starts the command (nix/in-rewind.sh).
//! Either way the builder becomes the job `rewind nix` would make of it.
//!
//! The machine comes from the derivation, never from this machine: the
//! `rewindFlags` attribute holds the options `rewind run` takes, so the
//! derivation's hash covers the clock, the seed and the schedule as it
//! covers the compiler.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::OnceLock;

use anyhow::{Context, Result, bail};
use clap::Parser;
use rewind_core::inspect::{self, Sent};
use rewind_core::nix::{self, Description};
use rewind_core::pmu::Vendor;
use rewind_core::tree::Unpack;
use rewind_core::{AtExit, Guest, Home, Run};
use rewind_trace::manifest::{Network, Peer};
use rewind_vmm::Machine;

use super::record::{self, MachineArgs, Report, Workload};

/// The arguments of `rewind build`.
#[derive(clap::Args)]
pub(crate) struct BuildArgs {
    /// The build's description: the JSON file Nix's external-builders
    /// setting starts its program with, version 1.
    pub(crate) description: PathBuf,
    /// Say the build is ready the way Nix's external-builders setting
    /// waits to hear, before anything else is printed.
    ///
    /// Give it in the setting's `args`, after `build`. Everything the
    /// command prints after is the build's log.
    #[arg(long)]
    pub(crate) external_builder: bool,
}

/// The derivation attribute that holds the machine: the options `rewind
/// run` takes for one, and --vendor, separated by spaces.
const FLAGS_ATTRIBUTE: &str = "rewindFlags";

/// The attribute that names the store layers a build mounts.
const LAYERS_ATTRIBUTE: &str = "rewindLayers";

/// The attribute that names the machines of a build that runs on more
/// than one: a JSON list, with the build itself first.
const NODES_ATTRIBUTE: &str = "rewindNodes";

/// The attribute that gives the latency of the network of `rewindNodes`,
/// in nanoseconds. Without it, the latency is the default.
const LATENCY_ATTRIBUTE: &str = "rewindLatencyNs";

/// The package pinned by the derivation, and the identity the Nix wrapper
/// sets for the running package. The wrapper always replaces this value.
const RUNTIME_ATTRIBUTE: &str = "rewindRuntime";
const ENV_RUNTIME: &str = "REWIND_RUNTIME";

/// The guest shipped by the pinned runtime package.
const RUNTIME_KERNEL: &str = "share/rewind/vmlinux";
const RUNTIME_INITRD: &str = "share/rewind/initrd";

/// What nix-daemon waits to read from an external builder before taking
/// the rest of what the builder prints as the build's log.
const READY: &str = "\x02\n";

/// How a `system` that asks for Rewind starts; the CPU vendor follows.
const SYSTEM_PREFIX: &str = "x86_64-rewind-";

/// The directory, in the build's scratch directory, the build's run is
/// kept in when REWIND_HOME names no other.
const SCRATCH_HOME: &str = "rewind";

/// The CPU vendors a build can be for.
#[derive(clap::ValueEnum, Clone, Copy, Debug, PartialEq, Eq)]
enum VendorArg {
    Amd,
    Intel,
}

impl VendorArg {
    /// The vendor as a `system` and --vendor spell it.
    fn name(self) -> &'static str {
        match self {
            VendorArg::Amd => "amd",
            VendorArg::Intel => "intel",
        }
    }

    /// The vendor as people write it.
    fn words(self) -> &'static str {
        match self {
            VendorArg::Amd => "AMD",
            VendorArg::Intel => "Intel",
        }
    }

    /// Whether this machine's CPU, `vendor`, is of this vendor.
    fn is(self, vendor: &Vendor) -> bool {
        matches!(
            (self, vendor),
            (VendorArg::Amd, Vendor::Amd { .. }) | (VendorArg::Intel, Vendor::Intel)
        )
    }
}

/// A derivation's `rewindFlags` attribute, read as a command line's
/// options are.
#[derive(Parser)]
#[command(
    no_binary_name = true,
    disable_help_flag = true,
    disable_version_flag = true
)]
struct MachineFlags {
    #[command(flatten)]
    machine: MachineArgs,
    /// The CPU vendor the build is for. Runs of the same inputs are the
    /// same on every machine of one vendor and differ between vendors, so
    /// a build refuses a machine of another.
    #[arg(long, value_enum)]
    vendor: Option<VendorArg>,
}

pub(crate) fn build(args: BuildArgs) -> Result<ExitCode> {
    let BuildArgs {
        description: path,
        external_builder,
    } = args;

    // nix-daemon takes nothing an external builder prints as the build's
    // log until this line, a failure's reason included, so the line goes
    // out before anything can fail.
    if external_builder {
        let mut out = std::io::stdout();
        out.write_all(READY.as_bytes())?;
        out.flush()?;
    }

    // The build and its machine, both from the derivation.
    let description = Description::read(&path)?;
    let runtime = pinned_runtime(&description, std::env::var(ENV_RUNTIME).ok().as_deref())?;
    let flags = machine_flags(&description)?;
    let vendor = vendor_asked(&description.system, flags.vendor)?;
    refuse_other_vendor(vendor, &Vendor::detect()?)?;

    // The run, with the builder's output as the build's log.
    let home = home_for(&description)?;
    let _in_use = home.in_use()?;
    let guest = Guest {
        kernel: runtime.join(RUNTIME_KERNEL),
        initrd: runtime.join(RUNTIME_INITRD),
        kernel_debug: std::env::var_os(rewind_core::home::ENV_KERNEL_DEBUG).map(PathBuf::from),
    };
    let workload = Workload::Described {
        description: Box::new(description.clone()),
        path,
        layers: layers_of(&description),
        network: network_of(&description)?,
    };
    let machine = flags.machine.read_at_exit();
    let at_exit = CopyAtExit {
        home: &home,
        description: &description,
        copied: OnceLock::new(),
    };
    let run = record::run_workload(
        &home,
        &guest,
        &workload,
        &machine,
        Report::Text,
        Some(&at_exit),
    )?;
    let status = run.manifest.outcome.as_ref().and_then(|o| o.status);
    if status != Some(0) {
        return Ok(record::exit_status(&run));
    }

    // The outputs: copied while the run was paused at the builder's exit,
    // or else from a fork of the run there. A copy at the exit that
    // failed fails the build, since a fork would read the same VM again.
    match at_exit.copied.into_inner() {
        Some(copied) => copied?,
        None => copy_outputs(&home, &run, &description)?,
    }
    Ok(ExitCode::SUCCESS)
}

/// Copies the outputs out of the VM while it is paused at the builder's
/// exit, when the run takes no keyframe there. This saves the keyframe
/// and the fork that `copy_outputs` reads from.
#[derive(Debug)]
struct CopyAtExit<'a> {
    /// The home the run is kept in.
    home: &'a Home,
    description: &'a Description,
    /// How the copy went, once the run has paused at the exit of a
    /// builder that exited 0. The run is recorded to its end whatever
    /// the copy found, and `rewind build` reports a failed copy after.
    copied: OnceLock<Result<()>>,
}

impl AtExit for CopyAtExit<'_> {
    fn at_exit(&self, machine: &mut Machine, step: u64, status: i32) {
        // A builder that failed has no outputs to copy.
        if status != 0 {
            return;
        }

        // Each output is an inspection of its own, and `tree_on` puts
        // the machine back to the builder's exit after each one. The VM
        // starts no second inspection while the first one's process is
        // still there.
        let copied = each_output(self.description, |in_vm, unpack| {
            inspect::tree_on(self.home, machine, step, None, in_vm, unpack)
        });

        // A run pauses at one exit, so no earlier copy is kept here.
        let _ = self.copied.set(copied);
    }
}

/// The machine `description`'s derivation asks for, from its
/// `rewindFlags` attribute. An error when the derivation has none, when
/// the attribute holds anything but the machine's options, or when it
/// leaves out an option whose default would come from this machine or
/// this day, which the derivation's hash would not cover.
fn machine_flags(description: &Description) -> Result<MachineFlags> {
    let name = &description.build.name;
    let Some(words) = description.attribute(FLAGS_ATTRIBUTE) else {
        bail!(
            "{name} has no {FLAGS_ATTRIBUTE} attribute; a derivation built in Rewind names its \
             machine there, as in {FLAGS_ATTRIBUTE} = \"--epoch 1790985600 --cpu v3-compat \
             --clock exits --vendor amd\""
        );
    };
    let flags = match MachineFlags::try_parse_from(words.split_whitespace()) {
        Ok(flags) => flags,
        Err(e) => bail!(
            "{name}'s {FLAGS_ATTRIBUTE}, {words:?}: {}",
            first_line(&e.to_string())
        ),
    };

    let unpinned = flags.machine.unpinned();
    if !unpinned.is_empty() {
        bail!(
            "{name}'s {FLAGS_ATTRIBUTE}, {words:?}, must also give {}: the date, CPU model \
             and clock must be pinned by the derivation. Use --cpu v3 or --cpu v3-compat \
             for a fixed CPU model",
            unpinned.join(", ")
        );
    }
    Ok(flags)
}

/// The store layers `description`'s derivation mounts, from its
/// `rewindLayers` attribute: image paths separated by white space. The
/// images must be inputs of the derivation, so that its hash covers them.
/// The attribute names each image by its store path, and the image's
/// file is in the directory this machine keeps the store in, which
/// `nix build --store` moves away from /nix/store.
fn layers_of(description: &Description) -> Vec<PathBuf> {
    let Some(words) = description.attribute(LAYERS_ATTRIBUTE) else {
        return Vec::new();
    };
    words
        .split_whitespace()
        .map(|word| match Path::new(word).strip_prefix(nix::STORE) {
            Ok(in_store) => description.real_store.join(in_store),
            Err(_) => PathBuf::from(word),
        })
        .collect()
}

/// A machine in a derivation's `rewindNodes` attribute. The first machine
/// is the build, which gives only its VLANs.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct Node {
    /// The program the machine boots as PID 1, a file in an input of the
    /// derivation.
    boot: Option<String>,
    /// The memory of the machine in MiB.
    mem: Option<u64>,
    /// The VLANs of the machine, one NIC on each.
    #[serde(default)]
    vlans: Vec<usize>,
    /// The number of the machine in the last byte of its MACs.
    number: Option<u8>,
}

/// The network `description`'s derivation asks for, from its
/// `rewindNodes` attribute; nothing when the derivation has none. The
/// first node is the build: its program and memory come from the
/// derivation, so the node gives only its VLANs. Each other node is a
/// peer that boots its own program, which must be in an input of the
/// derivation, so that the derivation's hash covers it. A node can give
/// the number in the last byte of its MACs; node `i` has the number
/// `i + 1` otherwise.
fn network_of(description: &Description) -> Result<Option<Network>> {
    let name = &description.build.name;
    let latency = description.attribute(LATENCY_ATTRIBUTE);
    let Some(text) = description.attribute(NODES_ATTRIBUTE) else {
        if latency.is_some() {
            bail!("{name} gives {LATENCY_ATTRIBUTE} but no {NODES_ATTRIBUTE}");
        }
        return Ok(None);
    };
    let latency_ns = match latency {
        None => Network::DEFAULT_LATENCY_NS,
        Some(text) => match text.trim().parse::<u64>() {
            Ok(ns) if ns > 0 => ns,
            _ => bail!(
                "{name}'s {LATENCY_ATTRIBUTE}, {text:?}, is not a number of nanoseconds above 0"
            ),
        },
    };
    let nodes: Vec<Node> = serde_json::from_str(&text)
        .with_context(|| format!("{name}'s {NODES_ATTRIBUTE} is not a list of nodes"))?;
    let Some((first, others)) = nodes.split_first() else {
        bail!("{name}'s {NODES_ATTRIBUTE} is empty; give no attribute for one machine");
    };
    if first.boot.is_some() || first.mem.is_some() {
        bail!(
            "{name}'s {NODES_ATTRIBUTE} gives a boot or mem for node 0, the build itself; \
             the build boots its own builder, with the memory of {FLAGS_ATTRIBUTE}"
        );
    }
    let peers = others
        .iter()
        .enumerate()
        .map(|(i, node)| {
            let index = i + 1;
            let Some(boot) = &node.boot else {
                bail!("{name}'s {NODES_ATTRIBUTE} gives no boot for node {index}");
            };
            let in_input = description
                .build
                .inputs
                .iter()
                .any(|input| Path::new(boot).starts_with(input));
            if !in_input {
                bail!(
                    "{name}'s {NODES_ATTRIBUTE} boots node {index} from {boot}, which is not \
                     in an input of the derivation"
                );
            }
            Ok(Peer {
                boot: boot.clone(),
                mem_mib: node.mem.unwrap_or(record::DEFAULT_MEM_MIB),
                vlans: node.vlans.clone(),
                number: node.number,
            })
        })
        .collect::<Result<Vec<_>>>()?;
    let network = Network {
        vlans: first.vlans.clone(),
        number: first.number,
        peers,
        latency_ns,
    };
    // Two machines with one number would have one MAC on a common VLAN.
    let numbers: Vec<usize> = std::iter::once(network.number())
        .chain((0..network.peers.len()).map(|i| network.peer_number(i)))
        .collect();
    for (index, number) in numbers.iter().enumerate() {
        if let Some(other) = numbers[..index].iter().position(|n| n == number) {
            bail!(
                "{name}'s {NODES_ATTRIBUTE} gives node {other} and node {index} the number {number}"
            );
        }
    }
    Ok(Some(network))
}

/// Refuses a build whose runtime differs from the package the Nix wrapper
/// identified. The package's store path covers the VM, kernel and initrd.
fn pinned_runtime(description: &Description, actual: Option<&str>) -> Result<PathBuf> {
    let name = &description.build.name;
    let expected = description.attribute(RUNTIME_ATTRIBUTE).with_context(|| {
        format!(
            "{name} has no {RUNTIME_ATTRIBUTE}; use inRewind or onRewind to pin the Rewind package"
        )
    })?;
    let actual = actual.context("rewind build must run through the pinned Rewind Nix package")?;
    if expected != actual {
        bail!(
            "{name} requires Rewind package {expected}, but the configured builder is {actual}; \
             configure external-builders to use {expected}/bin/rewind"
        );
    }
    Ok(PathBuf::from(expected))
}

/// What clap says is wrong with a command line, without the usage that
/// follows it.
fn first_line(error: &str) -> &str {
    let line = error.lines().next().unwrap_or(error);
    line.strip_prefix("error: ").unwrap_or(line)
}

/// The vendor a build is for: the one its `system` ends with when the
/// system asks for Rewind, as `x86_64-rewind-amd` does, and the one
/// --vendor names. An error when neither names one or the two disagree.
fn vendor_asked(system: &str, flag: Option<VendorArg>) -> Result<VendorArg> {
    use clap::ValueEnum;

    let Some(name) = system.strip_prefix(SYSTEM_PREFIX) else {
        return flag.context(
            "rewindFlags must give --vendor amd or --vendor intel when the system names no CPU vendor",
        );
    };
    let Some(platform) = VendorArg::value_variants()
        .iter()
        .copied()
        .find(|v| v.name() == name)
    else {
        bail!(
            "the system {system} names no CPU vendor rewind knows: {SYSTEM_PREFIX}amd or {SYSTEM_PREFIX}intel"
        );
    };
    match flag {
        Some(flag) if flag != platform => bail!(
            "the system {system} is for {} and --vendor says {}",
            platform.name(),
            flag.name()
        ),
        _ => Ok(platform),
    }
}

/// Refuses to build for `asked` on a machine whose CPU is `host`'s. The
/// guest's fixed CPU model keeps the host's vendor, so the two vendors
/// make different runs, and outputs, of one derivation.
fn refuse_other_vendor(asked: VendorArg, host: &Vendor) -> Result<()> {
    if asked.is(host) {
        return Ok(());
    }
    bail!(
        "this build is for {} CPUs and this machine's is {host}; a run differs between \
         vendors, so the output would not be the one the derivation names",
        asked.words()
    )
}

/// The home a build's run is kept in: REWIND_HOME when set, as for any
/// command, and otherwise a directory in the build's scratch directory,
/// which nix-daemon removes with the build. Never the user's own home: a
/// build under nix-daemon runs as a build user, or in a sandbox, that has
/// none.
fn home_for(description: &Description) -> Result<Home> {
    if std::env::var_os(rewind_core::home::ENV_HOME).is_some() {
        return Home::open();
    }
    // Nix usually throws the scratch away after the build, so a crash
    // loses the whole home and no file in it needs to reach the disk in
    // order. With `--keep-failed`, or when you run `rewind build` by hand,
    // the scratch stays, and a power loss can leave its home damaged. Set
    // `REWIND_HOME` to keep a home that must stay correct.
    rewind_core::skip_syncs();
    Home::at(description.scratch.join(SCRATCH_HOME))
}

/// Copies each output out of the VM as `run` left it when the builder
/// exited, into the store on this machine. The copy comes from a fork of
/// the run, so reading the outputs is no part of the build.
fn copy_outputs(home: &Home, run: &Run, description: &Description) -> Result<()> {
    let end = run.last_step()?;
    each_output(description, |in_vm, unpack| {
        inspect::tree(home, run, end, None, in_vm, unpack)
    })
}

/// Copies each output of `description` into the store on this machine,
/// with `send` sending the tree at a path in the VM.
fn each_output(
    description: &Description,
    mut send: impl FnMut(&str, &mut Unpack) -> Result<Sent>,
) -> Result<()> {
    for (name, path) in &description.build.outputs {
        let file_name = path
            .file_name()
            .with_context(|| format!("output {name} has no name: {}", path.display()))?;
        let mut unpack = Unpack::new(description.real_store.join(file_name));
        let in_vm = path.to_string_lossy();
        match send(&in_vm, &mut unpack)
            .with_context(|| format!("copying output {name} out of the VM"))?
        {
            Sent::Whole => unpack.finish()?,
            Sent::NotFound(_) => {
                bail!("the builder exited 0 without making output {name}, {in_vm}")
            }
            Sent::Failed(message) => bail!("copying output {name} out of the VM: {message}"),
        }
    }
    Ok(())
}

/// The arguments of `rewind layer`.
#[derive(clap::Args)]
pub(crate) struct LayerArgs {
    /// The image to write.
    pub(crate) out: PathBuf,
    /// The store paths to pack. The layer holds only these paths, not
    /// their closure: give the closure to have it all.
    pub(crate) paths: Vec<PathBuf>,
    /// A file that names more store paths, one on each line, as the
    /// `store-paths` file of Nix's `closureInfo` does.
    #[arg(long, value_name = "FILE")]
    pub(crate) paths_from: Option<PathBuf>,
}

pub(crate) fn layer(args: &LayerArgs) -> Result<ExitCode> {
    let mut paths = args.paths.clone();
    if let Some(file) = &args.paths_from {
        let text =
            std::fs::read_to_string(file).with_context(|| format!("reading {}", file.display()))?;
        paths.extend(text.lines().filter(|l| !l.is_empty()).map(PathBuf::from));
    }
    if paths.is_empty() {
        bail!("a layer needs at least one store path");
    }
    rewind_core::image::from_store_paths(Path::new(nix::STORE), &paths, &args.out)?;
    Ok(ExitCode::SUCCESS)
}

#[cfg(test)]
mod tests {
    // The machine a derivation names, read from descriptions written by
    // hand into a temporary directory, with no VM.
    use serde_json::{Value, json};

    use super::*;

    /// A description of a build named greet for `system`, with `flags` as
    /// its rewindFlags attribute when given, read from a build directory
    /// of the test's own.
    fn described(test: &str, system: &str, flags: Option<&str>) -> Description {
        let mut env = json!({"name": "greet"});
        if let Some(flags) = flags {
            env[FLAGS_ATTRIBUTE] = json!(flags);
        }
        described_with(test, system, env, &[])
    }

    /// A description of a build with the environment `env` and the input
    /// paths `inputs`, read from a build directory of the test's own.
    fn described_with(test: &str, system: &str, env: Value, inputs: &[&str]) -> Description {
        let dir = std::env::temp_dir().join(format!("rewind-build-{test}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("build")).unwrap();
        let description = Description::parse(&json!({
            "version": 1,
            "builder": "/bin/sh",
            "args": [],
            "env": env,
            "inputPaths": inputs,
            "outputs": {"out": "/nix/store/0000000000000000000000000000000b-greet"},
            "storeDir": "/nix/store",
            "realStoreDir": "/nix/store",
            "system": system,
            "tmpDir": dir.join("build"),
            "tmpDirInSandbox": "/build",
            "topTmpDir": dir,
        }))
        .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        description
    }

    /// Why `flags` as a derivation's rewindFlags is refused.
    fn refusal(test: &str, flags: Option<&str>) -> String {
        match machine_flags(&described(test, "x86_64-linux", flags)) {
            Ok(_) => panic!("{flags:?} was taken"),
            Err(e) => e.to_string(),
        }
    }

    #[test]
    fn a_build_requires_the_pinned_runtime() {
        // A description must name the running package. Missing metadata,
        // an unwrapped executable and another package are all refused.
        const PINNED: &str = "/nix/store/pinned-rewind";
        const OTHER: &str = "/nix/store/other-rewind";
        let mut description = described("runtime", "x86_64-linux", None);
        let missing = pinned_runtime(&description, Some(PINNED)).unwrap_err();
        assert!(missing.to_string().contains("has no rewindRuntime"));

        description
            .build
            .env
            .insert(RUNTIME_ATTRIBUTE.to_string(), PINNED.to_string());
        assert_eq!(
            pinned_runtime(&description, Some(PINNED)).unwrap(),
            PathBuf::from(PINNED)
        );
        assert!(pinned_runtime(&description, None).is_err());
        let mismatch = pinned_runtime(&description, Some(OTHER)).unwrap_err();
        let message = mismatch.to_string();
        assert!(message.contains(PINNED), "{message}");
        assert!(message.contains(OTHER), "{message}");
        assert!(message.contains("configure external-builders"), "{message}");
    }

    #[test]
    fn a_derivation_names_its_layers_where_the_store_is_kept() {
        // A derivation's rewindLayers names the layers by their store
        // paths. With the store kept in another directory, as with
        // `nix build --store`, each layer is read from there, whether the
        // layer is a store path or a file inside one. A derivation
        // without the attribute has no layers.
        const ELSEWHERE: &str = "/elsewhere/nix/store";
        let mut description = described("layers", "x86_64-linux", None);
        assert!(layers_of(&description).is_empty());

        description.build.env.insert(
            LAYERS_ATTRIBUTE.to_string(),
            "/nix/store/aaa-base /nix/store/bbb-tools/layer.erofs".to_string(),
        );
        assert_eq!(
            layers_of(&description),
            [
                PathBuf::from("/nix/store/aaa-base"),
                PathBuf::from("/nix/store/bbb-tools/layer.erofs"),
            ]
        );

        description.real_store = PathBuf::from(ELSEWHERE);
        assert_eq!(
            layers_of(&description),
            [
                PathBuf::from("/elsewhere/nix/store/aaa-base"),
                PathBuf::from("/elsewhere/nix/store/bbb-tools/layer.erofs"),
            ]
        );
    }

    #[test]
    fn a_derivation_names_its_whole_machine() {
        // A derivation's rewindFlags with the epoch, the CPU model and
        // the clock is taken, the vendor with it. One with no attribute,
        // or without any of the three, is refused, naming what is
        // missing: each would otherwise come from this day or this
        // machine. A host CPU and an unknown option are refused too.
        let whole = "--epoch 1790985600 --seed 3 --cpu v3-compat --clock exits --vendor amd";
        let flags = machine_flags(&described("whole", "x86_64-linux", Some(whole))).unwrap();
        assert_eq!(flags.vendor, Some(VendorArg::Amd));
        assert!(flags.machine.unpinned().is_empty());

        let none = refusal("none", None);
        assert!(none.contains("greet has no rewindFlags"), "{none}");
        let bare = refusal("bare", Some("--seed 3"));
        assert!(bare.contains("--epoch, --cpu, --clock"), "{bare}");
        let auto = refusal("auto", Some("--epoch 5 --cpu v3 --clock auto"));
        assert!(auto.contains("must also give --clock"), "{auto}");
        assert!(!auto.contains("--epoch,"), "{auto}");
        let host = refusal("host", Some("--epoch 5 --cpu host --clock exits"));
        assert!(host.contains("--cpu"), "{host}");
        let unknown = refusal("unknown", Some("--epoch 5 --root /"));
        assert!(
            unknown.contains("unexpected argument '--root'"),
            "{unknown}"
        );
        assert!(!unknown.contains("Usage"), "{unknown}");
    }

    #[test]
    fn a_derivation_names_the_nodes_of_its_network() {
        // rewindNodes gives the VLANs of the build, node 0, and each
        // peer's program, memory and VLANs. A peer without mem gets the
        // default memory, and the latency is the default. A derivation
        // without the attribute has no network.
        const TOOLS: &str = "/nix/store/0000000000000000000000000000000c-tools";
        let nodes = |test: &str, nodes: Value| {
            let env = json!({"name": "greet", NODES_ATTRIBUTE: nodes.to_string()});
            network_of(&described_with(test, "x86_64-linux", env, &[TOOLS]))
        };
        let network = nodes(
            "nodes",
            json!([
                {"vlans": [1]},
                {"boot": format!("{TOOLS}/bin/server"), "mem": 512, "vlans": [1, 2], "number": 5},
                {"boot": format!("{TOOLS}/bin/client")},
            ]),
        )
        .unwrap()
        .unwrap();
        assert_eq!(network.vlans, vec![1]);
        assert_eq!(network.number(), 1);
        assert_eq!(network.peer_number(0), 5);
        assert_eq!(network.peer_number(1), 3);
        assert_eq!(network.latency_ns, Network::DEFAULT_LATENCY_NS);
        assert_eq!(
            network.peers,
            vec![
                Peer {
                    boot: format!("{TOOLS}/bin/server"),
                    mem_mib: 512,
                    vlans: vec![1, 2],
                    number: Some(5),
                },
                Peer {
                    boot: format!("{TOOLS}/bin/client"),
                    mem_mib: record::DEFAULT_MEM_MIB,
                    vlans: vec![],
                    number: None,
                },
            ]
        );
        assert!(
            network_of(&described("no-nodes", "x86_64-linux", None))
                .unwrap()
                .is_none()
        );

        // Node 0 is the build, so it gives no program or memory. A peer
        // must give a program in an input, so the derivation's hash
        // covers it. An empty list, an unknown key and a list that is
        // not JSON are refused too.
        let refused = |test: &str, list: Value, says: &str| {
            let error = nodes(test, list).unwrap_err();
            let error = format!("{error:#}");
            assert!(error.contains(says), "{error}");
        };
        let server = format!("{TOOLS}/bin/server");
        refused("empty", json!([]), "is empty");
        refused("boot0", json!([{"boot": server}]), "for node 0");
        refused("mem0", json!([{"mem": 512}]), "for node 0");
        refused("noboot", json!([{}, {"vlans": [1]}]), "no boot for node 1");
        refused(
            "outside",
            json!([{}, {"boot": "/nix/store/0000000000000000000000000000000d-other/bin/x"}]),
            "not in an input",
        );
        refused("unknown", json!([{"name": "a"}]), "not a list of nodes");
        refused(
            "same",
            json!([{"number": 2}, {"boot": server}]),
            "gives node 0 and node 1 the number 2",
        );
        refused("large", json!([{"number": 256}]), "not a list of nodes");
        refused("text", json!("server"), "not a list of nodes");
    }

    #[test]
    fn a_derivation_gives_the_latency_of_its_network() {
        // rewindLatencyNs sets the latency of the network. It must be a
        // number above 0, and a derivation without rewindNodes has no
        // network for it.
        let network = |test: &str, nodes: Option<Value>, latency: &str| {
            let mut env = json!({"name": "greet", LATENCY_ATTRIBUTE: latency});
            if let Some(nodes) = nodes {
                env[NODES_ATTRIBUTE] = json!(nodes.to_string());
            }
            network_of(&described_with(test, "x86_64-linux", env, &[]))
        };
        let one = || Some(json!([{"vlans": [1]}]));
        let set = network("latency-set", one(), "1000000").unwrap().unwrap();
        assert_eq!(set.latency_ns, 1_000_000);

        let refused = |test: &str, nodes: Option<Value>, latency: &str, says: &str| {
            let error = format!("{:#}", network(test, nodes, latency).unwrap_err());
            assert!(error.contains(says), "{error}");
        };
        refused("latency-zero", one(), "0", "above 0");
        refused("latency-text", one(), "1ms", "above 0");
        refused("latency-alone", None, "1000000", "but no rewindNodes");
    }

    #[test]
    fn the_vendor_comes_from_the_system_or_the_flag() {
        // A system that asks for Rewind ends with the vendor, and an
        // ordinary one leaves the vendor to --vendor. The two together
        // must agree, and a system for a vendor rewind does not know is
        // refused. A build for one vendor is refused on the other's CPU.
        let intel = Some(VendorArg::Intel);
        assert_eq!(
            vendor_asked("x86_64-rewind-amd", None).unwrap(),
            VendorArg::Amd
        );
        assert_eq!(
            vendor_asked("x86_64-rewind-intel", intel).unwrap(),
            VendorArg::Intel
        );
        assert_eq!(
            vendor_asked("x86_64-linux", intel).unwrap(),
            VendorArg::Intel
        );
        assert!(vendor_asked("x86_64-linux", None).is_err());
        assert!(vendor_asked("x86_64-rewind-amd", intel).is_err());
        assert!(vendor_asked("x86_64-rewind-via", None).is_err());

        let zen = Vendor::Amd { family: 25 };
        refuse_other_vendor(VendorArg::Amd, &zen).unwrap();
        refuse_other_vendor(VendorArg::Intel, &Vendor::Intel).unwrap();
        let err = refuse_other_vendor(VendorArg::Intel, &zen).unwrap_err();
        assert!(err.to_string().contains("for Intel CPUs"), "{err}");
        assert!(refuse_other_vendor(VendorArg::Amd, &Vendor::Other("x".into())).is_err());
    }
}
