//! machined-imager — builds bootable machined disk images in pure userspace.

use clap::{Parser, Subcommand};
use std::path::PathBuf;

mod apk;
mod arch;
mod boot;
mod build;
mod cpio;
mod fetch;
mod image;
mod initramfs;
mod manifest;
mod modules;
mod pki;
mod rpi;
mod sdboot;

#[derive(Parser)]
#[command(name = "machined-imager", version)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
// The Build variant is large by design (many CLI fields); boxing individual
// PathBufs would add allocations for a one-shot parse — not worth it.
#[allow(clippy::large_enum_variant)]
enum Command {
    /// Build a bootable disk image.
    Build {
        /// Target architecture.
        #[arg(long, value_parser = ["x86_64", "aarch64", "aarch64-rpi", "aarch64-mbr"])]
        arch: String,
        /// Image identity baked into the initramfs (/etc/machined/image-id), reported via the API.
        #[arg(long, default_value = "dev")]
        image_id: String,
        /// Path to the static machined binary (musl).
        #[arg(long)]
        machined: PathBuf,
        /// Machine config YAML to embed (validated before embedding).
        #[arg(long)]
        config: PathBuf,
        /// Output image path.
        #[arg(long)]
        out: PathBuf,
        /// Image size in bytes (sparse). Default 4 GiB.
        #[arg(long, default_value_t = 4 * 1024 * 1024 * 1024)]
        size: u64,
        /// Optional pre-generated PKI dir (ca.pem, ca.key, server.pem, server.key)
        /// copied to pki/ on the boot partition. SECURITY: FAT has no unix
        /// permissions, so ca.key lands world-readable on the image — treat the
        /// resulting image / SD card as containing private key material.
        #[arg(long)]
        pki_dir: Option<PathBuf>,
        /// Also copy kernel + initramfs to this dir (for QEMU -kernel boot).
        #[arg(long)]
        emit_boot: Option<PathBuf>,
        /// Optional overlay dir copied verbatim into the boot staging tree.
        /// Useful for baking extra binaries/config (e.g. a Kubernetes payload)
        /// onto the FAT /boot partition without editing the artifact manifest.
        #[arg(long)]
        overlay: Option<PathBuf>,
        /// Artifact manifest path.
        #[arg(long, default_value = "crates/imager/artifacts.toml")]
        manifest: PathBuf,
        /// Download cache dir.
        #[arg(long, default_value = "target/imager-cache")]
        cache: PathBuf,
    },
    /// Generate a node PKI dir (CA + server identity + machinectl client bundle).
    ///
    /// SECURITY: when this dir is baked into an image, it lands world-readable on
    /// the FAT boot partition (FAT has no unix permissions). Treat the resulting
    /// image / SD card as containing private key material.
    GenPki {
        #[arg(long)]
        out: PathBuf,
    },
}

fn main() -> anyhow::Result<()> {
    match Cli::parse().command {
        Command::Build {
            arch,
            image_id,
            machined,
            config,
            out,
            size,
            pki_dir,
            emit_boot,
            overlay,
            manifest,
            cache,
        } => build::build(
            &fetch::HttpFetcher,
            &build::BuildOpts {
                arch: &arch,
                image_id: &image_id,
                machined: &machined,
                config: &config,
                out: &out,
                size,
                pki_dir: pki_dir.as_deref(),
                emit_boot: emit_boot.as_deref(),
                overlay: overlay.as_deref(),
                manifest: &manifest,
                cache: &cache,
            },
        ),
        Command::GenPki { out } => pki::gen_pki(&out),
    }
}
