//! N42Board: the iPhone 5's (n42ap, recipe "n42") side of create.
//!
//! A port of Light Touch for Mac's N42Recipe.swift. Its store isn't written on the host: the volumes step is the
//! A6 bake (`a6_preparation`), and the store step formats new PPN media (`a6nand`) and restores it in the guest
//! as a restore does: the volumes as an allocated-block A6DI stream, and one one-shot of the IPSW's own restore
//! ramdisk with qemu-ios's it_initialize as its restored_external (`a6_restore`), which writes the stream through
//! the guest's disk driver, formats Data, makes the system keybag, seeds Data and the MobileGestalt cache, and
//! halts. Then kboot.bin, its kernel trusting the staged guest helpers (`a6_assets`), no NOR, and the first normal
//! boot (the seal), to the Home screen and the guest's own shutdown.
use crate::a6_assets;
use crate::a6_profile::Profile;
use crate::a6_restore;
use crate::a6_storage::A6StorageLayout;
use crate::a6nand;
use crate::boot::{self as machine, DeviceInfo};
use crate::create::{self, Board, Context};
use crate::entry::Recipe;
use crate::error::{Code, Error, Result};
use crate::fitcheck;
use crate::identity::UnitIdentity;
use crate::system_edits;
use crate::{files, k48_recipe, kboot, oneshot};
use serde_json::{Map, Value, json};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

pub const RECIPE: &str = "n42";
pub const SEED_PREFIX: &str = "iphone5";
pub const STORAGE: &str = "16g";
pub const MODEL_NUMBER: &str = "MD299";
pub const BOOT_STEP: &str = "Writing the identity";
pub const VOLUMES_STEP: &str = "Building the system and data volumes";
pub const STORE_STEP: &str = "Restoring the flash";
pub const KEYBAG_STEP: &str = "Creating the data-protection keybag";
/// A6Preparation.defaultBootArgs: kboot's (`kboot::DEFAULT_BOOT_ARGS`) and the AMFI setting the N42's boots use.
pub const A6_BOOT_ARGS: &str =
    "serial=3 debug=0x8 amfi_allow_any_signature=1 cs_enforcement_disable=1 enable-hsic=1 amfi_get_out_of_my_way=1";
/// The normal boot's: root on the LwVM System partition.
pub const BOOT_ARGS: &str = "serial=3 debug=0x8 amfi_allow_any_signature=1 cs_enforcement_disable=1 enable-hsic=1 amfi_get_out_of_my_way=1 rd=disk0s1";
pub const GUEST_TOOLS: &[&str] = &[
    "it_initialize",
    "it_mobilegestalt",
    "launchd-cache-template",
    "it_agent",
    "httpget-armv7",
    "itproxy-armv7",
    "ittrust-armv7",
    "libappsync.dylib",
];
pub const BASE_MACHINE_OPTIONS: [(&str, &str); 3] = [("ppn", "on"), ("camera", "on"), ("quiet-boot", "on")];
pub const FIRST_BOOT_DONE: &str = "Process SpringBoard (";
const LEGACY_LOCKDOWN_WIFI_MAC: &str = "00:00:00:00:00:00";
/// The restore boot's limit: 14G61's takes ~200 s on a Ryzen 7 3700X under Linux (120 s of it the restore job's
/// start delay); a phone is several times slower again, so the same two hours as the first boot.
pub const RESTORE_TIMEOUT: f64 = 7200.0;
// The restore writer sleeps forever on failure, and a panicked guest may never halt.
const RESTORE_FAILURES: [&str; 3] = ["panic(cpu ", "A6RESTORE FAIL", "it_keybag: FAILED"];
/// The first boot's limit: 14G61's migration lit SpringBoard after 380-430 s at a host load of 5 on a Mac, 800 s
/// at 30; on a Ryzen 7 3700X under Linux its last stretch alone takes ~25 minutes, and a phone is slower again.
pub const FIRST_BOOT_TIMEOUT: f64 = 7200.0;
/// How long after SpringBoard starts the first boot asks the guest to shut down (Swift's powerdown delay).
pub const FIRST_BOOT_POWERDOWN_DELAY: Duration = Duration::from_secs(30);

fn check_restore(r: &oneshot::OneShot, text: &str) -> Result<()> {
    let failure = text.lines().find_map(|line| {
        RESTORE_FAILURES.iter().find_map(|m| line.find(m).map(|i| line[i..].chars().take(160).collect::<String>()))
    });
    let why = if let Some(reason) = failure {
        reason
    } else if !r.exited {
        format!("no halt after {} s", r.seconds as i64)
    } else if !text.contains(a6_restore::RESTORE_DONE) || !text.contains(a6_restore::KEYBAG_DONE) {
        format!("halted without the keybag (exit {})", r.exit_code)
    } else {
        return Ok(());
    };
    Err(Error::new(Code::OneshotFailed, format!("restore boot: {why}")))
}

pub struct N42Board {
    pub profile: Profile,
    pub recipe: Recipe,
    pub helper_hardware: Option<DeviceInfo>,
    pub ident: Option<UnitIdentity>,
    pub vols: Option<system_edits::Built>,
    pub records: Option<PathBuf>,
    pub restore_ramdisk: Option<String>,
}

impl N42Board {
    pub fn new(o: &create::Options) -> Result<N42Board> {
        let recipe = o.entry.recipe.clone().ok_or_else(|| crate::unsupported!("{}: no recipe", o.entry.id))?;
        Ok(N42Board {
            profile: Profile::for_entry(&o.entry)?,
            recipe,
            helper_hardware: None,
            ident: None,
            vols: None,
            records: None,
            restore_ramdisk: None,
        })
    }

    pub fn machine_options(&self) -> BTreeMap<String, String> {
        let mut m: BTreeMap<String, String> =
            BASE_MACHINE_OPTIONS.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        if self.profile == Profile::Ios6 {
            m.insert("skg-probe".into(), "on".into());
        }
        for key in ["imei", "imsi", "iccid"] {
            if let Some(value) = self.ident.as_ref().and_then(|i| i.get(key)) {
                m.insert(key.into(), value.to_string());
            }
        }
        m
    }

    fn first_boot_done(&self) -> &str {
        if self.profile == Profile::Ios7 { "SpringBoard[" } else { FIRST_BOOT_DONE }
    }

    pub fn records(&self) -> Result<&Path> {
        self.records.as_deref().ok_or_else(|| create::filled("the volume records"))
    }

    pub fn vols(&self) -> Result<&system_edits::Built> {
        self.vols.as_ref().ok_or_else(|| create::filled("the volumes"))
    }

    pub fn ident(&self) -> Result<&UnitIdentity> {
        self.ident.as_ref().ok_or_else(|| create::filled("the identity"))
    }

    /// A preparation boot of `kboot` on the store at `nand` (BootRecipe.iPhone5 with Wi-Fi off, one-shot).
    fn one_shot_config(
        &self,
        kboot: &Path,
        nand: &Path,
        options: BTreeMap<String, String>,
        imei: Option<&str>,
        serial: &Path,
    ) -> Result<machine::BootConfig> {
        let hardware = self.helper_hardware.clone().ok_or_else(|| create::filled("the board's hardware"))?;
        let d = machine::IPad {
            boot: machine::IPadBoot::Kernel { image: kboot.to_string_lossy().into_owned(), writable_nor: None },
            nand: nand.to_string_lossy().into_owned(),
            overlay: None,
            die_id: None,
            wifi: false,
            machine_options: options,
        };
        Ok(machine::iphone5(
            &d,
            &hardware,
            &format!("file:{}", serial.display()),
            &["-audio".into(), "driver=none".into()],
            None,
            &[],
            imei,
        ))
    }

    /// Write every input the restore boot reads (`a6_restore::Staged` names them) and kboot.bin.
    pub fn stage_store(&mut self, c: &mut Context) -> Result<a6_restore::Staged> {
        self.restore_ramdisk = Some(a6_restore::RESTORE_RAMDISK.to_string());
        let vols = self.vols()?;
        let ident = self.ident()?;
        let layout = A6StorageLayout::standard();
        let work = &c.work;
        let stream = a6_restore::stage(&vols.system, &vols.data, work, &layout)?;
        a6nand::create(&c.nand)?;
        let plan = self.records()?.join("activation-plan.plist");
        let inputs = a6_restore::BundleInputs {
            decrypted: c.decrypted()?,
            initializer: &c.o.guest_tools.join("it_initialize"),
            mobile_gestalt: Some(&c.o.guest_tools.join("it_mobilegestalt")),
            factory_format: true,
            data_seed: &vols.data,
            seed_base_system: &vols.system,
            activation_plan: if plan.is_file() { Some(&plan) } else { None },
            guest_assets_system: &vols.system,
            work,
            identity: ident,
        };
        let selected = if self.profile != Profile::Ios10 {
            let key =
                c.e().keys.get("RestoreRamDisk").ok_or_else(|| crate::unsupported!("missing erase ramdisk key"))?;
            let stem = Path::new(&key.file)
                .file_stem()
                .ok_or_else(|| crate::unsupported!("invalid erase ramdisk name"))?
                .to_string_lossy();
            Some(c.decrypted()?.join(format!("{stem}-ramdisk.dmg")))
        } else {
            None
        };
        let mut staged = a6_restore::write_bundle(&inputs, c.now, &|l| c.log(l), self.profile, selected.as_deref())?;
        staged.stream = stream;
        // The normal boot's kernel: patch the A6 trust table while the System image is present.
        let kernel = std::fs::read(c.dec_file("kernelcache.mach")?)?;
        let normal_kernel = if self.profile == Profile::Ios10 {
            let assets = a6_assets::prepare(&kernel, &vols.system, None)?;
            a6_assets::knowing_amfid(&assets.kernel, &assets.assets)?
        } else if self.profile == Profile::Ios7 && c.cydia.is_some() {
            k48_recipe::jailbreak_kernel(&kernel, &|line| c.log(line))
        } else {
            kernel
        };
        let boot_args = if self.profile == Profile::Ios7 && c.cydia.is_some() {
            format!("{} {}", self.profile.boot_args(), k48_recipe::JAILBREAK_BOOT_ARG)
        } else {
            self.profile.boot_args().to_string()
        };
        kboot::write_rooted(
            c.decrypted()?,
            &c.file("kboot.bin"),
            ident,
            &boot_args,
            None,
            Some(&normal_kernel),
            Some("disk0s1"),
        )?;
        let _ = std::fs::remove_file(&vols.system);
        let _ = std::fs::remove_file(&vols.data);
        Ok(staged)
    }
}

impl Board for N42Board {
    fn arch(&self) -> &str {
        "armv7"
    }
    fn seed_prefix(&self) -> String {
        SEED_PREFIX.to_string()
    }
    fn boot_step(&self) -> String {
        BOOT_STEP.to_string()
    }
    fn volumes_step(&self) -> String {
        VOLUMES_STEP.to_string()
    }
    fn store_step(&self) -> String {
        STORE_STEP.to_string()
    }
    fn keybag_step(&self) -> String {
        KEYBAG_STEP.to_string()
    }
    fn data_protection(&self) -> bool {
        false
    }
    fn needs_seal(&self) -> bool {
        // iOS 6 has no iOS 10 migration records to seal. The restore already verifies and unmounts native Data.
        if matches!(self.profile, Profile::Ios6 | Profile::Ios8) {
            // 12H143's launchd does not print a serial completion marker; the first normal Start runs the migration.
            return false;
        }
        // LT_N42_FIRST_BOOT=off (diagnostic): no first boot here; the device's first Start runs the migration.
        std::env::var("LT_N42_FIRST_BOOT").as_deref() != Ok("off")
    }
    fn shipped(&self) -> Vec<String> {
        vec!["kboot.bin".to_string()]
    }
    fn check(&mut self, c: &mut Context) -> Result<()> {
        // 14G61 lacks the Lockdown Services.plist required by the shared installer.
        if self.profile == Profile::Ios10 && self.recipe.option("jailbreak") == Some(true) {
            return Err(crate::unsupported!("Jailbreak isn't supported on iPhone 5 with iOS 10.3.4"));
        }
        if self.profile == Profile::Ios8 && self.recipe.option("jailbreak") == Some(true) {
            return Err(crate::unsupported!("Jailbreak isn't supported on iPhone 5 with iOS 8.4 yet"));
        }
        if self.profile == Profile::Ios6 && self.recipe.option("ca_ogl") != Some(true) {
            return Err(crate::unsupported!(
                "iPhone 5 iOS 6 requires the shared GL CoreAnimation pipeline (ca_ogl=true)"
            ));
        }
        if matches!(self.profile, Profile::Ios6 | Profile::Ios7 | Profile::Ios8) && !c.o.apps.is_empty() {
            return Err(crate::unsupported!(
                "iPhone 5 iOS 6, 7 and 8 preparation does not support preinstalled apps yet"
            ));
        }
        let boot = self.recipe.boot.as_deref().unwrap_or("kboot");
        if self.recipe.storage != STORAGE || boot != "kboot" {
            return Err(crate::unsupported!("{}: storage {}, boot {boot}", c.e().id, self.recipe.storage));
        }
        if !c.o.helper_path.is_file() {
            return Err(crate::internal!(
                "the restore boot needs --helper (LightTouchDevice); got {}",
                c.o.helper_path.display()
            ));
        }
        self.helper_hardware = Some(c.o.helper.hardware(machine::Board::N42)?);
        let mut required = match self.profile {
            Profile::Ios6 => vec!["it_initialize", "it_agent", "launchd-cache-template", "OpenGLES", "gles-names.h"],
            Profile::Ios7 => {
                let mut tools = GUEST_TOOLS.to_vec();
                tools.extend(["OpenGLES", "gles-names.h"]);
                tools
            }
            Profile::Ios8 => {
                let mut tools: Vec<&str> =
                    GUEST_TOOLS.iter().copied().filter(|name| *name != "launchd-cache-template").collect();
                tools.extend(["OpenGLES", "gles-names.h"]);
                tools
            }
            Profile::Ios10 => GUEST_TOOLS.to_vec(),
        };
        if self.profile == Profile::Ios6 && self.recipe.option("appsync") == Some(true) {
            required.push(crate::system_edits::helpers::APPSYNC);
        }
        if self.profile == Profile::Ios6 && self.recipe.option("gl_test") == Some(true) {
            required.push(crate::system_edits::helpers::GL_TEST.0);
            required.push(crate::system_edits::helpers::GL_TEST_JOB);
        }
        let missing: Vec<&str> = required.iter().copied().filter(|n| !c.o.guest_tools.join(n).is_file()).collect();
        if !missing.is_empty() {
            return Err(crate::internal!("--guest-tools {} lacks {}", c.o.guest_tools.display(), missing.join(", ")));
        }
        Ok(())
    }
    fn identity(&mut self, _c: &mut Context, seed: &str, path: &Path) -> Result<Option<String>> {
        // iOS 7 and 8 lockdownd hash a zero WiFiAddress; the interface still uses the identity's real MAC.
        let base = UnitIdentity::synthesize(seed, STORAGE, Some(MODEL_NUMBER))?.adding_imei(seed);
        let ident = if matches!(self.profile, Profile::Ios7 | Profile::Ios8) {
            base.with_a6_udid_using_wifi(LEGACY_LOCKDOWN_WIFI_MAC)
        } else {
            base.with_a6_udid()
        };
        ident.write(path)?;
        let udid = ident.udid().map(str::to_string);
        self.ident = Some(ident);
        Ok(udid)
    }
    fn boot_files(&mut self, c: &mut Context) -> Result<()> {
        let kernel = std::fs::read(c.dec_file("kernelcache.mach")?)?;
        fitcheck::check_boot_args(&c.fit, Some(&kernel), self.profile.boot_args())?;
        Ok(())
    }
    fn volumes(&mut self, c: &mut Context) -> Result<()> {
        let records = c.work.join("a6");
        let setup_finished = c.e().released.as_deref().and_then(release_noon);
        let inputs = crate::a6_preparation::Inputs {
            jailbreak: c.cydia.as_deref(),
            appsync: self.recipe.option("appsync") == Some(true),
            gl_test: self.recipe.option("gl_test") == Some(true),
            ipsw: &c.o.ipsw,
            decrypted: c.decrypted()?,
            helpers: &c.o.guest_tools,
            out: &records,
            language: c.o.language.clone(),
            keyboards: c.o.keyboards.clone(),
            seed: Some(c.seed.clone()),
            setup_finished,
            now: c.now,
        };
        let mut vols = match self.profile {
            Profile::Ios6 => crate::a6_ios6::volumes(&inputs, &c.fit, &|s| c.log(s))?,
            Profile::Ios7 | Profile::Ios8 | Profile::Ios10 => {
                crate::a6_preparation::volumes(&inputs, &c.fit, &|s| c.log(s))?
            }
        };
        let system = c.work.join("system.img");
        let data = c.work.join("data.img");
        std::fs::rename(&vols.system, &system)?;
        std::fs::rename(&vols.data, &data)?;
        vols.system = system;
        vols.data = data;
        for n in &vols.notes {
            c.warn(n);
        }
        // The guest trusts Chestnut from its first start (a6_pairing): its key and pair record in Data, the host's
        // side in the prepared folder.
        if matches!(self.profile, Profile::Ios7 | Profile::Ios8 | Profile::Ios10) {
            let ident = self.ident.as_ref().ok_or_else(|| create::filled("the identity"))?;
            let udid = ident.udid().ok_or_else(|| create::filled("the UDID"))?;
            let wifi = if matches!(self.profile, Profile::Ios7 | Profile::Ios8) {
                LEGACY_LOCKDOWN_WIFI_MAC
            } else {
                ident.get("wifi-mac").unwrap_or_default()
            };
            let pairing = crate::a6_pairing::make(udid, wifi, c.now)?;
            pairing.install(&vols.data, &c.e().build)?;
            pairing.write_host(&c.o.out)?;
            c.log(&format!("Paired with Chestnut at preparation (host {})", pairing.host_id));
        }
        c.activation = vols.activation.clone();
        c.guest_package = vols.guest_package.clone();
        c.engine = vols.engine.clone();
        self.records = Some(records);
        self.vols = Some(vols);
        Ok(())
    }
    /// The restore boot: the IPSW's own restore ramdisk with it_initialize as its restored_external writes the
    /// A6DI stream through the guest's disk driver, formats Data, makes the system keybag, seeds Data and the
    /// MobileGestalt cache, and halts (A6RESTORE DONE). Then kboot.bin stays for the normal boot.
    fn store(&mut self, c: &mut Context) -> Result<()> {
        let staged = self.stage_store(c)?;
        let mut options = self.machine_options();
        let imei = options.remove("imei");
        options.insert("restore-image".to_string(), staged.stream.to_string_lossy().into_owned());
        let serial = c.work.join("restore.log");
        let config = self.one_shot_config(&staged.kboot_restore, &c.nand, options, imei.as_deref(), &serial)?;
        let (r, text) = oneshot::run(
            &c.o.helper,
            &config.argv,
            &serial,
            RESTORE_FAILURES,
            None,
            RESTORE_TIMEOUT,
            &|l| c.log(l),
            None,
        )?;
        for line in
            text.lines().filter(|l| l.contains("A6RESTORE") || l.contains("A6NATIVE") || l.contains("it_keybag:"))
        {
            c.log(line);
        }
        check_restore(&r, &text)?;
        for n in [a6_restore::STREAM, a6_restore::RESTORE_RAMDISK, a6_restore::KBOOT_RESTORE] {
            let _ = std::fs::remove_file(c.work.join(n));
        }
        Ok(())
    }

    /// The first normal boot (the other boards' seal boot): kboot.bin on the restored store until SpringBoard is
    /// up, then the guest's own shutdown, so the store keeps iOS's minutes-long data migration done and a clean
    /// FTL, and a new device's first Start fits the app's boot budget. Fails unless the guest halted by itself.
    fn seal(&mut self, c: &mut Context) -> Result<()> {
        let mut options = self.machine_options();
        let imei = options.remove("imei");
        let serial = c.work.join("seal.log");
        let config = self.one_shot_config(&c.file("kboot.bin"), &c.nand, options, imei.as_deref(), &serial)?;
        let done = self.first_boot_done();
        let (r, text) = oneshot::run_powerdown(
            &c.o.helper,
            &config.argv,
            &serial,
            done,
            FIRST_BOOT_POWERDOWN_DELAY,
            FIRST_BOOT_TIMEOUT,
            &|l| c.log(l),
        )?;
        if !(r.exited && text.contains(done)) {
            return Err(Error::new(
                Code::OneshotFailed,
                format!(
                    "first boot: {} after {} s",
                    if text.contains(done) { "no clean halt" } else { "no Home screen" },
                    r.seconds as i64
                ),
            ));
        }
        Ok(())
    }
    fn lock(&mut self, c: &Context) -> Result<Value> {
        let nand_files: Map<String, Value> =
            c.nand_hashes.iter().map(|(f, h)| (f.clone(), Value::String(h.clone()))).collect();
        let machine: Map<String, Value> =
            self.machine_options().into_iter().map(|(k, v)| (k, Value::String(v))).collect();
        Ok(json!({
            "boot_strategy": "kboot",
            "tool": {
                "helper": c.o.helper_path.to_string_lossy(),
                "helper_sha256": files::sha256_file(&c.o.helper_path)?,
            },
            "inputs": {
                "kernelcache": "kernelcache.mach", "devicetree": "DeviceTree.bin",
                "restore_ramdisk": self.restore_ramdisk.clone().map(Value::String).unwrap_or(Value::Null),
            },
            "outputs": {"nand": {"files": Value::Object(nand_files)}, "kboot": file_record(c, "kboot.bin")?},
            "skip_setup": true,
            "gl_test": self.profile == Profile::Ios6 && self.recipe.option("gl_test") == Some(true),
            // network_tools: the network helpers are on the system volume (sideload::ITPROXY), as the runtime asks.
            "derived": if self.profile == Profile::Ios10 {
                json!({"guest_tools": "installed", "network_tools": "system"})
            } else {
                json!({"guest_tools": "installed"})
            },
            "machine": Value::Object(machine),
        }))
    }
}

fn file_record(c: &Context, name: &str) -> Result<Value> {
    Ok(json!({"path": name, "sha256": files::sha256_file(&c.file(name))?}))
}

/// `ISO8601DateFormatter().date(from: released + "T12:00:00Z")`, as Unix seconds.
fn release_noon(date: &str) -> Option<i64> {
    let mut p = date.split('-');
    let y: i64 = p.next()?.parse().ok()?;
    let m: i64 = p.next()?.parse().ok()?;
    let d: i64 = p.next()?.parse().ok()?;
    if !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }
    let y = y - i64::from(m <= 2);
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    Some((era * 146_097 + doe - 719_468) * 86_400 + 43_200)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restore_requires_a_clean_halt_after_the_keybag() {
        let halt = oneshot::OneShot { exited: true, exit_code: 0, marker: false, seconds: 3.0 };
        let written = "mount_hfs: Could not create property\r\nA6RESTORE DONE records=36281\r\n";
        let done = format!("{written}{}; halting\n", a6_restore::KEYBAG_DONE);
        check_restore(&halt, &done).unwrap();
        assert!(check_restore(&halt, written).is_err());
        assert!(check_restore(&oneshot::OneShot { exited: false, ..halt }, &done).is_err());
        for reason in ["A6RESTORE FAIL disk readback errno=5", "it_keybag: FAILED: no device"] {
            let err = check_restore(&halt, &format!("{done}\r{reason}\r\n")).unwrap_err();
            assert_eq!(err.code, Code::OneshotFailed);
            assert_eq!(err.message, format!("restore boot: {reason}"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn restore_stops_a_helper_that_does_not_halt_after_panic() {
        let serial = std::env::temp_dir().join(format!("n42-restore-{}.log", std::process::id()));
        let helper = oneshot::Helper { program: "/bin/sh".into(), prefix: vec!["-c".into()], own: false };
        for cpu in 0..2 {
            let reason = format!("panic(cpu {cpu}): prefetch abort");
            let args =
                [r#"echo "$1" > "$0"; exec sleep 10"#.into(), serial.to_string_lossy().into_owned(), reason.clone()];
            let (r, text) = oneshot::run(&helper, &args, &serial, RESTORE_FAILURES, None, 5.0, &|_| {}, None).unwrap();
            std::fs::remove_file(&serial).unwrap();
            assert!(r.marker && !r.exited);
            assert_eq!(check_restore(&r, &text).unwrap_err().message, format!("restore boot: {reason}"));
        }
    }

    #[test]
    fn release_noon_14g61() {
        assert_eq!(release_noon("2019-07-22"), Some(1_563_796_800));
    }

    #[test]
    fn ios6_enables_shared_services() {
        let catalog = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Portable/firmware/firmware-catalog.json");
        let entry = crate::entry::Entry::load_from_catalog(&catalog, "n42ap-10B350").unwrap();
        let recipe = entry.recipe.unwrap();
        assert_eq!(recipe.option("appsync"), Some(true));
        assert_eq!(recipe.option("ca_ogl"), Some(true));
    }

    #[test]
    fn a6_boot_args_extend_kboots() {
        assert_eq!(A6_BOOT_ARGS, format!("{} amfi_get_out_of_my_way=1", crate::kboot::DEFAULT_BOOT_ARGS));
        assert_eq!(BOOT_ARGS, format!("{A6_BOOT_ARGS} rd=disk0s1"));
    }
    #[test]
    fn boot_args_are_the_swift_ones() {
        assert!(BOOT_ARGS.starts_with("serial=3 debug=0x8 amfi_allow_any_signature=1"));
        assert!(BOOT_ARGS.ends_with("amfi_get_out_of_my_way=1 rd=disk0s1"));
    }
}
