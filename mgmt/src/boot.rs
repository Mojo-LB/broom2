// boot.rs — iPXE boot menu.
// GET /boot.ipxe?mac=&ip=  (URL handed out by the built-in DHCP) → dynamic iPXE menu: images, default
//   item + countdown; on timeout → the default.
// GET /boot/start?image=&mac=&ip=  (a menu choice chains here) → logs "client … started" and returns
//   that image's boot script.
// GET /boot/capture?mac=&ip=  (menu [C]) → the stage kernel in capture mode: this machine's disk → a golden.
// POST /api/boot/local?mac=&drive=  (Windows stage, legacy BIOS) → that machine's next /boot.ipxe boots its disk, once.
// "Boot menu on the PCs" off (Settings page; on by default): /boot.ipxe answers with a short script that boots the one
//   thing the server holds for the machine instead — its next start only (Devices page: Capture / deploy, the
//   installer, a shell), else work started for it (maintenance session, Add hardware), else its own choice (Devices
//   page), else the automatic entry — with no menu and no shell on the PC; nothing to boot → a line on its screen, and
//   it asks again. /boot/start, /boot/diskless, /boot/maint and /boot/capture then only answer for what /boot.ipxe
//   handed that machine. POST /api/machines/boot, /api/machines/next (owner) → a machine's own choice / next start.
// iPXE (snponly.efi, BIOS: undionly.kpxe) is embedded in the binary — the built-in TFTP server (tftp.rs) serves it from memory.
use axum::{
    extract::{Query, State},
    http::{StatusCode, header},
    response::IntoResponse,
};
use parking_lot::Mutex;
use std::collections::HashMap;
use std::sync::LazyLock;
use tracing::{info, warn};

use crate::SharedState;
use crate::db::Machine;

/// iPXE built by mgmt/ipxe/build.sh (upstream + mgmt/ipxe/patches) (upgrading the mgmt binary = upgrading iPXE too).
pub(crate) fn snponly_efi() -> &'static [u8] {
    crate::assets::bytes("ipxe/snponly.efi")
}
/// The legacy BIOS twin (same build, mgmt/ipxe/bios.ipxe embedded): PXE ROMs of BIOS clients (DHCP arch 0) load it.
pub(crate) fn undionly_kpxe() -> &'static [u8] {
    crate::assets::bytes("ipxe/undionly.kpxe")
}
/// Official Secure Boot iPXE (mgmt/ipxe/fetch-signed.sh), served under `sb/` when "Secure Boot clients" is on:
/// the iPXE shim (signed by Microsoft) loads `sb/snponly.efi` (signed by the iPXE CA) by name from the same directory.
pub(crate) fn sb_shim_efi() -> &'static [u8] {
    crate::assets::bytes("ipxe/signed/snponly-shim.efi")
}
pub(crate) fn sb_ipxe_efi() -> &'static [u8] {
    crate::assets::bytes("ipxe/signed/snponly.efi")
}

type Q = Query<HashMap<String, String>>;

/// mac + ip from the query, validated: these endpoints are open to anyone and both values go into the log, so
/// anything that is not a MAC / an IPv4 address (e.g. a URL-encoded newline forging a log line) is dropped.
fn client_ids(q: &HashMap<String, String>) -> (String, String) {
    let mac = q.get("mac").and_then(|m| crate::devices::norm_mac(m));
    let ip = q
        .get("ip")
        .and_then(|i| i.parse::<std::net::Ipv4Addr>().ok())
        .map(|i| i.to_string());
    (mac.unwrap_or_default(), ip.unwrap_or_else(|| "?".into()))
}

/// Client identity from the query (iPXE expands ${net0/mac} = "34:5a:60:7b:2b:1d", ${net0/ip}):
/// (mac, ip, its row in the Machines table).
fn client(st: &SharedState, q: &HashMap<String, String>) -> (String, String, Option<Machine>) {
    let (mac, ip) = client_ids(q);
    let m = if mac.is_empty() {
        None
    } else {
        crate::machines::by_mac(st, &mac).ok().flatten()
    };
    (mac, ip, m)
}

fn script(body: String) -> impl IntoResponse {
    ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], body)
}

/// Legacy BIOS hand-off (no BootNext there): mac → (BIOS drive, until when). The machine's next /boot.ipxe boots that
/// local disk instead of the menu, once. Short-lived: a stale entry must never let a later boot skip its reset. Room
/// for a slow restart (RAID option ROMs): always set right after the stage reset the child, so waiting is harmless.
static LOCAL: LazyLock<Mutex<HashMap<String, (u8, u64)>>> = LazyLock::new(Default::default);
const LOCAL_S: u64 = 300;

/// A BIOS drive number as the stage sends it: "0x80".."0x8f" (the firmware's hard disks).
fn bios_drive(s: &str) -> Option<u8> {
    let d = u8::from_str_radix(s.strip_prefix("0x")?, 16).ok()?;
    (0x80..=0x8f).contains(&d).then_some(d)
}

/// POST /api/boot/local?mac=&drive=0x80 — the Windows stage on a legacy BIOS machine is done: its next PXE boot goes
/// to that disk. Taken only from the address the machine's menu choice came from (pxe_ip, /boot/start): another host
/// on the LAN cannot make a machine skip its reset.
pub async fn local(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Q,
) -> StatusCode {
    let (mac, _) = client_ids(&q);
    let peer = peer.ip().to_canonical().to_string();
    let drive = q.get("drive").and_then(|d| bios_drive(d));
    let from_it = st.pxe_ip.lock().get(&mac).is_some_and(|ip| *ip == peer);
    let (false, Some(d), true) = (mac.is_empty(), drive, from_it) else {
        warn!(
            "local boot refused - mac {mac:?} - drive {drive:?} - from {peer} (not where its menu choice came from)"
        );
        return StatusCode::FORBIDDEN;
    };
    let now = crate::now_secs();
    let mut l = LOCAL.lock();
    l.retain(|_, (_, until)| *until > now);
    l.insert(mac.clone(), (d, now + LOCAL_S));
    StatusCode::NO_CONTENT
}

/// The local disk `mac` is handed to (once), if the stage asked within LOCAL_S.
fn take_local(mac: &str) -> Option<u8> {
    let now = crate::now_secs();
    let mut l = LOCAL.lock();
    l.retain(|_, (_, until)| *until > now);
    l.remove(mac).map(|(d, _)| d)
}

pub async fn render(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Q,
) -> impl IntoResponse {
    let (mac, ip, mut m) = client(&st, &q);
    // Legacy BIOS: the Windows stage just handed this machine to its local disk (once) — before anything else.
    if let Some(d) = Some(&mac)
        .filter(|m| !m.is_empty())
        .and_then(|m| take_local(m))
    {
        let who = m
            .as_ref()
            .and_then(|m| m.hostname.clone())
            .unwrap_or_else(|| mac.clone());
        info!(
            "client {who} -> local disk 0x{d:02x} (Windows stage done, legacy BIOS) - mac {mac} - ip {ip}"
        );
        // The firmware refusing it → `exit`: the BIOS goes on to its next boot device (the disk, by its own order).
        return script(format!(
            "#!ipxe\nsanboot --no-describe --drive 0x{d:02x} || exit\n"
        ));
    }
    // New machines group on (Groups page): an unknown PC joins it by itself and waits there for an admin.
    let new_grp = crate::machines::new_group(&st);
    if m.is_none()
        && !mac.is_empty()
        && let Some(g) = new_grp.clone()
    {
        let (st2, mac2) = (st.clone(), mac.clone());
        let peer = peer.ip().to_canonical().to_string();
        m = tokio::task::spawn_blocking(move || crate::machines::join_new(&st2, &mac2, &peer, &g))
            .await
            .unwrap_or_default();
    }
    let waiting = m
        .as_ref()
        .is_some_and(|m| crate::machines::waiting(m, new_grp.as_deref()));
    let host = m.as_ref().and_then(|m| m.hostname.clone());
    // License generation (a counter, never the key) → stage rebuilds base when it changes.
    let lic = m
        .as_ref()
        .filter(|m| m.license_key.is_some())
        .map(|m| m.license_gen);
    let h = host.as_deref().unwrap_or("-");
    let images = entries(&st, m.as_ref()).await;
    if pc_menu(&st) {
        info!(
            "client {} boot menu - mac {mac} - ip {ip} - hostname {h}",
            host.as_deref().unwrap_or(&mac)
        );
        // Clamp: menu_script does timeout_s * 1000 (would overflow / panic on a huge stored value).
        let timeout_s = crate::db::num(&*st.db, "boot_timeout", 3u64).min(3600);
        // A machine waiting in the new-machines group is not "registered" for its disks: they are never partitioned
        // without asking (the stage asks on its screen), as for an unknown PC — until an admin moves it to its group.
        return script(menu_script(
            &images,
            timeout_s,
            host.as_deref(),
            lic,
            m.is_some() && !waiting,
            secure_boot(&st),
            waiting.then_some(WAITING_NOTE),
        ));
    }
    // No menu on the PCs: it boots what the server holds for it.
    let who = host.clone().unwrap_or_else(|| mac.clone());
    // Its next start only (Devices page), taken once: Capture / deploy and the shell are answered here.
    let once = m.as_ref().and_then(|m| take_once(&st, m.id));
    match once.as_deref() {
        Some("capture") => {
            info!("client {who} - mac {mac} - ip {ip}: Capture / deploy, set for this start");
            return script(capture_script(&st, &mac, &ip));
        }
        Some("shell") => {
            info!("client {who} - mac {mac} - ip {ip}: iPXE shell, set for this start");
            return script(shell_script());
        }
        _ => {}
    }
    let install = (once.as_deref() == Some("install"))
        .then(|| images.iter().find(|i| i.chain.ends_with(INSTALL)))
        .flatten();
    if once.as_deref() == Some("install") && install.is_none() {
        warn!(
            "client {who} - mac {mac}: the installer was set for this start, but it is no golden's maintenance machine with an ISO"
        );
    }
    let own = m.as_ref().and_then(|m| choice_of(&st, m.id));
    let sel = install.or_else(|| pick(&images, own.as_deref()));
    // A machine waiting in the new-machines group is not "registered" for its disks: they are never partitioned
    // without asking (the stage asks on its screen), as for an unknown PC — until an admin moves it to its group.
    let note = match sel {
        Some(_) => None,
        None if waiting => Some(WAITING_NOTE),
        None if m.is_none() => Some(UNKNOWN_NOTE),
        None => Some(NOTHING_NOTE),
    };
    let what = sel.map_or("nothing", |i| i.name.as_str());
    // A PC with nothing to boot asks again every few seconds: one line when its answer changes, not one per question.
    if told(&mac, what) {
        info!("client {who} boots {what} - mac {mac} - ip {ip} - hostname {h}");
        if sel.is_none() && !waiting && m.is_some() {
            crate::notices::add(
                &st,
                &format!("boot-none:{mac}"),
                &format!(
                    "{who} ({mac}) has nothing to boot: give its group a golden or an image, or choose one for it on the Devices page"
                ),
            );
        }
    }
    if let Some(i) = sel {
        grant(&mac, &i.chain);
    }
    script(boot_script(
        sel,
        host.as_deref(),
        lic,
        m.is_some() && !waiting,
        note,
    ))
}

/// What machine `m` (None: a PC not in the Machines table) can boot, with the automatic one marked: the diskless
/// goldens it boots / maintains first, then the images of its group.
async fn entries(st: &SharedState, m: Option<&Machine>) -> Vec<MenuImage> {
    let mut images = menu_images(st.db.images().unwrap_or_default(), m);
    if let Some(mm) = m.cloned() {
        let st2 = st.clone();
        let dl = tokio::task::spawn_blocking(move || crate::diskless::menu_entries(&st2, &mm))
            .await
            .unwrap_or_default();
        if dl.iter().any(|e| e.default) {
            images.iter_mut().for_each(|i| i.is_default = false);
        }
        let dl = dl.into_iter().map(|e| MenuImage {
            name: e.text,
            chain: e.chain,
            is_default: e.default,
        });
        images = dl.chain(images).collect();
    }
    images
}

/// The end of the chain of a golden's installer entry (diskless::menu_entries).
const INSTALL: &str = "&do=install";

/// Work an admin started for this machine — its maintenance session, a waiting "Add hardware" job — comes before its
/// own choice.
fn admin_work(i: &MenuImage) -> bool {
    ["/boot/maint?", "/boot/onboard?", "/boot/diag?"]
        .iter()
        .any(|p| i.chain.starts_with(p))
}

/// The one entry a machine boots: admin work that is its automatic entry, else its own choice (Devices page) while
/// that is still one of its entries, else the automatic one. None: nothing is selected for it.
fn pick<'a>(images: &'a [MenuImage], own: Option<&str>) -> Option<&'a MenuImage> {
    let auto = images.iter().find(|i| i.is_default);
    if auto.is_some_and(admin_work) {
        return auto;
    }
    own.and_then(|c| images.iter().find(|i| i.chain == c && !admin_work(i)))
        .or(auto)
}

/// On the screen of a machine waiting in the new-machines group.
pub(crate) const WAITING_NOTE: &str = "New PC: waiting for an admin to move it to its group";
/// On the screen of a registered machine with nothing to boot.
const NOTHING_NOTE: &str = "No system is selected for this PC yet (web admin: Devices)";
/// On the screen of a PC that is not in the Machines table, with no image for every machine.
const UNKNOWN_NOTE: &str = "This PC is not registered on the server yet (web admin: Devices)";

// ---------- "Boot menu on the PCs" (Settings page) ----------

/// "1" (the default): every PC shows the boot menu. "0": no menu and no shell on the PCs — each boots what the server
/// holds for it.
const PC_MENU_KEY: &str = "pc_boot_menu";
/// The setting as tftp.rs reads it (no database there): set at start (`pc_menu_init`) and with every change.
static MENU_OFF: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

/// The PCs show the boot menu (the default).
pub(crate) fn pc_menu(st: &SharedState) -> bool {
    st.db.get_config(PC_MENU_KEY, "1") != "0"
}

/// At start (main.rs): autoexec.ipxe is served before a PC first asks /boot.ipxe.
pub(crate) fn pc_menu_init(st: &SharedState) {
    MENU_OFF.store(!pc_menu(st), std::sync::atomic::Ordering::Relaxed);
}

/// For autoexec.ipxe (tftp.rs), which every PC runs before it asks /boot.ipxe.
pub(crate) fn pc_menu_off() -> bool {
    MENU_OFF.load(std::sync::atomic::Ordering::Relaxed)
}

pub(crate) fn set_pc_menu(st: &SharedState, on: bool) -> Result<(), String> {
    st.db
        .set_config(PC_MENU_KEY, if on { "1" } else { "0" })
        .map_err(|e| e.to_string())?;
    MENU_OFF.store(!on, std::sync::atomic::Ordering::Relaxed);
    Ok(())
}

const MENU_IS_ON: &str = "the PCs show the boot menu (Settings): turn it off there to choose on the server what a PC boots";

// ---------- a machine's own choice, and its next start only (Devices page) ----------

/// machine id → the chain of the entry it boots instead of the automatic one.
const CHOICE_KEY: &str = "boot_choice";
/// machine id → what its next start is, once.
const ONCE_KEY: &str = "boot_once";
/// How long a next-start action waits for the machine to start.
pub(crate) const ONCE_S: u64 = 3600;
/// What a next start can be.
pub(crate) const ONCE_WHAT: [&str; 3] = ["capture", "install", "shell"];

#[derive(serde::Serialize, serde::Deserialize, Clone, Debug, PartialEq)]
pub(crate) struct Once {
    pub what: String,
    /// Unix time it is dropped at, unused.
    pub until: u64,
}

fn map<T: serde::de::DeserializeOwned>(st: &SharedState, key: &str) -> HashMap<String, T> {
    serde_json::from_str(&st.db.get_config(key, "{}")).unwrap_or_default()
}

fn store<T: serde::Serialize>(
    st: &SharedState,
    key: &str,
    m: &HashMap<String, T>,
) -> Result<(), String> {
    st.db
        .set_config(key, &serde_json::to_string(m).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())
}

pub(crate) fn choice_of(st: &SharedState, id: i64) -> Option<String> {
    map::<String>(st, CHOICE_KEY).remove(&id.to_string())
}

fn set_choice(st: &SharedState, id: i64, chain: Option<&str>) -> Result<(), String> {
    let mut m = map::<String>(st, CHOICE_KEY);
    match chain {
        Some(c) => m.insert(id.to_string(), c.to_string()),
        None => m.remove(&id.to_string()),
    };
    store(st, CHOICE_KEY, &m)
}

/// Machine `id`'s next start, while it still waits.
pub(crate) fn once_of(st: &SharedState, id: i64) -> Option<Once> {
    map::<Once>(st, ONCE_KEY)
        .remove(&id.to_string())
        .filter(|o| o.until > crate::now_secs())
}

fn set_once(st: &SharedState, id: i64, what: Option<&str>) -> Result<(), String> {
    let now = crate::now_secs();
    let mut m = map::<Once>(st, ONCE_KEY);
    m.retain(|_, o| o.until > now);
    match what {
        Some(w) => m.insert(
            id.to_string(),
            Once {
                what: w.to_string(),
                until: now + ONCE_S,
            },
        ),
        None => m.remove(&id.to_string()),
    };
    store(st, ONCE_KEY, &m)
}

/// The next start of machine `id`, taken: it is this start.
fn take_once(st: &SharedState, id: i64) -> Option<String> {
    let o = once_of(st, id)?;
    if let Err(e) = set_once(st, id, None) {
        warn!("next start of machine {id}: {e}");
    }
    Some(o.what)
}

/// A deleted machine leaves no choice behind for a later one with its number.
pub(crate) fn forget(st: &SharedState, id: i64) {
    let _ = set_choice(st, id, None);
    let _ = set_once(st, id, None);
}

/// What the Devices page shows of machine `m`'s boot: its entries (the automatic one marked), its own choice, what
/// it boots now, and its next start while that waits.
pub(crate) async fn info_of(st: &SharedState, m: &Machine) -> serde_json::Value {
    let images = entries(st, Some(m)).await;
    let own = choice_of(st, m.id);
    let sel = pick(&images, own.as_deref());
    serde_json::json!({
        "entries": images.iter().filter(|i| !admin_work(i)).map(|i| serde_json::json!({
            "chain": i.chain, "name": i.name, "auto": i.is_default,
        })).collect::<Vec<_>>(),
        "choice": own.filter(|c| images.iter().any(|i| &i.chain == c)),
        "boots": sel.map(|i| i.name.clone()),
        "work": sel.is_some_and(admin_work),
        "install": images.iter().any(|i| i.chain.ends_with(INSTALL)),
        "once": once_of(st, m.id),
        "once_s": ONCE_S,
        "menu": pc_menu(st),
    })
}

/// Machine `m` boots the entry with `chain` instead of the automatic one (None: automatic again).
pub(crate) async fn choose(
    st: &SharedState,
    m: &Machine,
    chain: Option<&str>,
) -> Result<(), String> {
    if chain.is_some() && pc_menu(st) {
        return Err(MENU_IS_ON.into());
    }
    if let Some(c) = chain {
        let images = entries(st, Some(m)).await;
        if !images.iter().any(|i| i.chain == c && !admin_work(i)) {
            return Err("that is not one of this machine's systems".into());
        }
    }
    set_choice(st, m.id, chain)
}

/// Machine `m`'s next start only: "capture", "install" (a golden's maintenance machine with an ISO) or "shell"; None
/// takes it back.
pub(crate) async fn next(st: &SharedState, m: &Machine, what: Option<&str>) -> Result<(), String> {
    if what.is_some() && pc_menu(st) {
        return Err(MENU_IS_ON.into());
    }
    match what {
        None => {}
        Some("install") => {
            let images = entries(st, Some(m)).await;
            if !images.iter().any(|i| i.chain.ends_with(INSTALL)) {
                return Err(
                    "the installer is for a golden's maintenance machine, with an ISO chosen for that golden".into(),
                );
            }
        }
        Some(w) if ONCE_WHAT.contains(&w) => {}
        Some(w) => return Err(format!("unknown next start: {w}")),
    }
    set_once(st, m.id, what)
}

// ---------- only what /boot.ipxe handed out is served ----------

/// mac → (the chain /boot.ipxe just gave it, until when): /boot/start, /boot/diskless and /boot/maint answer for that
/// one only, so a PC cannot ask for another entry by hand (iPXE's own command line cannot be taken out of the
/// official signed build).
static GRANT: LazyLock<Mutex<HashMap<String, (String, u64)>>> = LazyLock::new(Default::default);
/// Long enough for a slow firmware between the two requests; the machine asks /boot.ipxe again at every start.
const GRANT_S: u64 = 300;
/// These endpoints are public: a flood of made-up MACs must not grow the tables.
const TABLE_MAX: usize = 4096;

fn grant(mac: &str, chain: &str) {
    if mac.is_empty() {
        return;
    }
    let now = crate::now_secs();
    let mut g = GRANT.lock();
    g.retain(|_, (_, until)| *until > now);
    if g.len() < TABLE_MAX || g.contains_key(mac) {
        g.insert(mac.to_string(), (chain.to_string(), now + GRANT_S));
    }
}

/// `want` (a chain without the machine's own values, as diskless::menu_entries / menu_images write it) is what
/// /boot.ipxe handed `mac` a moment ago.
pub(crate) fn granted(mac: &str, want: &str) -> bool {
    let now = crate::now_secs();
    GRANT
        .lock()
        .get(mac)
        .is_some_and(|(c, until)| *until > now && c == want)
}

/// A boot handler outside this file may answer `mac` for `want`: always with the boot menu on the PCs, else only when
/// /boot.ipxe handed it that.
pub(crate) fn handed(st: &SharedState, mac: &str, want: &str) -> bool {
    pc_menu(st) || granted(mac, want)
}

/// The answer to a machine asking for something /boot.ipxe did not hand it.
fn not_granted(mac: &str, ip: &str, want: &str) -> String {
    warn!(
        "client {mac} - ip {ip}: asked for {want}, which the server did not select for it - refused"
    );
    again("The server did not select that for this PC")
}

/// mac → (what it was last told to boot, when that was logged).
static TOLD: LazyLock<Mutex<HashMap<String, (String, u64)>>> = LazyLock::new(Default::default);
/// A machine still waiting is logged again after this long.
const TOLD_S: u64 = 600;

/// True when `what` is news for `mac` (then noted): a machine that boots is logged at every start, one that waits and
/// asks again every few seconds only when its answer changes or after TOLD_S.
fn told(mac: &str, what: &str) -> bool {
    let now = crate::now_secs();
    let mut t = TOLD.lock();
    t.retain(|_, (_, at)| now.saturating_sub(*at) <= TOLD_S);
    let waiting = what == "nothing";
    if waiting && t.get(mac).is_some_and(|(w, _)| w == what) {
        return false;
    }
    if waiting && (t.len() < TABLE_MAX || t.contains_key(mac)) {
        t.insert(mac.to_string(), (what.to_string(), now));
    } else {
        t.remove(mac);
    }
    true
}

/// First line before a kernel boot (Windows stage, Capture, Linux images): free every image iPXE still holds. iPXE
/// hands the kernel ALL its registered images as the initrd, and the autoexec.ipxe script the EFI build loads by itself
/// (tftp.rs) stays registered: its text then comes first in the initrd → "Initramfs unpacking failed: invalid magic at
/// start of compressed archive" → kernel panic (seen 4 Nov 2026 on a UEFI client booting the stage). Scripts running
/// right now are not in the list while they run, so this only drops leftovers.
pub(crate) const FREE_IMAGES: &str = "imgfree\n";

/// "Secure Boot clients" switch (Network page): clients run the official signed iPXE.
fn secure_boot(st: &SharedState) -> bool {
    st.db.get_config("ipxe_signed", "0") == "1"
}

/// Under Secure Boot, iPXE boots the Canonical-signed Ubuntu kernel (Windows stage or Linux golden) through Ubuntu's
/// Microsoft-signed shim (from the stage bundle, publish::refresh_shim → tftp/shim/). None when the switch is off or
/// no shim is there yet (the server fetches the stage bundle at start, when the switch is turned on, and from here).
fn shim_line(st: &SharedState, what: &str) -> Option<String> {
    if !secure_boot(st) {
        return None;
    }
    if !crate::tftp_dir().join("shim/shimx64.efi").is_file() {
        // Fetch the stage bundle (it carries the shim) in the background — at most every 10 minutes, a room of
        // booting clients must not start a download each.
        static LAST_TRY: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let now = crate::now_secs();
        let last = LAST_TRY.load(std::sync::atomic::Ordering::Relaxed);
        if now.saturating_sub(last) >= 600
            && LAST_TRY
                .compare_exchange(
                    last,
                    now,
                    std::sync::atomic::Ordering::Relaxed,
                    std::sync::atomic::Ordering::Relaxed,
                )
                .is_ok()
        {
            tokio::task::spawn_blocking(crate::publish::prepare_stage);
        }
        warn!(
            "{what}: no shim/shimx64.efi yet — fetching the stage bundle; Secure Boot clients can boot once it is in"
        );
        return None;
    }
    // Only on EFI iPXE: a legacy BIOS client (undionly.kpxe) has no Secure Boot and no `shim` command.
    Some(format!(
        "iseq ${{platform}} pcbios || shim http://{}/tftp/shim/shimx64.efi\n",
        st.db.get_config("dhcp_server_ip", "")
    ))
}

/// The images a machine of group `grp` may boot (each image's groups; none = every machine).
fn allowed(images: Vec<crate::db::Image>, grp: Option<&str>) -> Vec<crate::db::Image> {
    images
        .into_iter()
        .filter(|i| crate::machines::for_group(&i.groups, grp))
        .collect()
}

/// Menu entries = the images of the machine's group. Default: the machine's own image (Devices page), else the global
/// one — whichever is on its menu; neither → no default (no countdown).
fn menu_images(images: Vec<crate::db::Image>, m: Option<&Machine>) -> Vec<MenuImage> {
    let images = allowed(images, m.and_then(|m| m.grp.as_deref()));
    let own = m
        .and_then(|m| m.image_id)
        .filter(|id| images.iter().any(|i| i.id == *id));
    let def = own.or_else(|| images.iter().find(|i| i.is_default).map(|i| i.id));
    images
        .into_iter()
        .map(|i| MenuImage {
            is_default: Some(i.id) == def,
            chain: format!("/boot/start?image={}", i.name),
            name: i.name,
        })
        .collect()
}

/// A menu choice: log the boot + hand over the image's boot script.
pub async fn start(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Q,
) -> impl IntoResponse {
    let (mac, ip, m) = client(&st, &q);
    let grp = m.as_ref().and_then(|m| m.grp.clone());
    let base_image = m.as_ref().and_then(|m| m.base_image);
    let host = m.and_then(|m| m.hostname);
    // Image names are [A-Za-z0-9_-]; keep only those (the value is logged and echoed into the iPXE script).
    let name: String = q
        .get("image")
        .map_or("", String::as_str)
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(*c, '_' | '-'))
        .take(64)
        .collect();
    let who = host.clone().unwrap_or_else(|| mac.clone());
    let h = host.as_deref().unwrap_or("-");
    let want = format!("/boot/start?image={name}");
    if !pc_menu(&st) && !granted(&mac, &want) {
        return script(not_granted(&mac, &ip, &want));
    }
    if !mac.is_empty() {
        // Went through PXE: /api/booted (Windows) and /api/license compare against this. The IP remembered (Machines
        // page, Register) is the connection's — not the ?ip= the client claims.
        let peer = peer.ip().to_canonical().to_string();
        st.saw_pxe(&mac, Some(&peer));
    }
    // Only an image of the machine's group (as on its menu): a hand-typed choice of another group's image is refused.
    let mine = allowed(st.db.images().unwrap_or_default(), grp.as_deref());
    let img = mine.iter().find(|i| i.name == name);
    if img.is_none() && st.db.image_by_name(&name).ok().flatten().is_some() {
        warn!(
            "client {who} chose image {name:?} - mac {mac} - ip {ip}: not for its group ({}), back to the menu",
            grp.as_deref().unwrap_or("none")
        );
        return script(format!(
            "#!ipxe\necho Image '{name}' is not for this machine's group\nsleep 3\nchain /boot.ipxe?mac=${{net0/mac}}&ip=${{net0/ip}}\n"
        ));
    }
    let boot = img
        .and_then(|i| i.boot_script.as_deref())
        .map(str::trim)
        .filter(|s| !s.is_empty());
    script(match (img, boot) {
        (Some(i), Some(bs)) => {
            // No menu on the PCs → no shell either: a failed disk hook goes back to the machine's script instead of
            // iPXE's command line (it says so and asks the server again).
            let bs = if pc_menu(&st) {
                bs.to_string()
            } else {
                bs.replace("|| shell", "|| exit 1")
            };
            info!(
                "client {who} started - mac {mac} - ip {ip} - hostname {h} - image {name} ({})",
                i.os
            );
            if !mac.is_empty() {
                crate::bench::boot_started(&mac, &name);
            }
            // Per-boot switches the Windows stage reads from its cmdline (broom.base= / broom.strict=), and the Broom
            // SSD layout both OSes use (broom.lxgb= Linux share, broom.wbgb= writeback inside it). The Linux share:
            // the Linux goldens this machine may boot.
            let strict = st.db.get_config("strict_reset", "0") == "1";
            let linux_sizes = mine
                .iter()
                .filter(|i| i.os == "linux" && i.use_ssd && i.hash.is_some())
                .filter_map(|i| {
                    std::fs::metadata(crate::images_dir().join(&i.name).join("image.img"))
                        .ok()
                        .map(|m| m.len())
                });
            format!(
                "#!ipxe\nset broom-srv {}\nset broom-base {}\nset broom-strict {}\nset broom-lxgb {}\nset broom-wbgb {WB_GB}\nset broom-ssd {}\nset broom-hide {}\n{FREE_IMAGES}{}{bs}\n",
                // The server's address at boot time — boot scripts use ${broom-srv}, so changing the Server IP needs
                // no republish.
                st.db.get_config("dhcp_server_ip", ""),
                // Base mode: this machine boots this image's base itself (Machines page).
                (base_image == Some(i.id)) as u8,
                strict as u8,
                linux_share_gb(linux_sizes),
                (i.use_ssd || i.os == "windows") as u8,
                // A Linux image hides the machine's other disks itself (broom.hide=); the Windows stage asks
                // /api/disks/report.
                (!mac.is_empty() && crate::disks::hide_for(&st, &mac)) as u8,
                shim_line(&st, &format!("image {}", i.name)).unwrap_or_default()
            )
        }
        _ => {
            warn!(
                "client {who} chose image {name:?} - mac {mac} - ip {ip}: not published, back to the menu"
            );
            format!(
                "#!ipxe\necho Image '{name}' is not published yet (no boot_script)\nsleep 3\n\
                 chain /boot.ipxe?mac=${{net0/mac}}&ip=${{net0/ip}}\n"
            )
        }
    })
}

/// Menu [C]: this machine's disk to the server as an image's golden, or an image onto it. The Windows stage kernel
/// boots with broom.capture=1: it only brings the network up and runs `bootrom-mgmt capture` (capture.rs), fetched
/// from /broom-capture, which asks for an owner account on screen.
pub async fn capture(State(st): State<SharedState>, Query(q): Q) -> impl IntoResponse {
    let (mac, ip) = client_ids(&q);
    // No menu on the PCs: Capture is a machine's next start (Devices page), answered by /boot.ipxe itself.
    if !pc_menu(&st) {
        return script(not_granted(&mac, &ip, "/boot/capture"));
    }
    script(capture_script(&st, &mac, &ip))
}

/// The script of Capture / deploy: the menu's [C], or a machine's next start set on the Devices page.
fn capture_script(st: &SharedState, mac: &str, ip: &str) -> String {
    let back = "sleep 5\nchain /boot.ipxe?mac=${net0/mac}&ip=${net0/ip}\n";
    let stage = crate::tftp_dir().join("broom-stage");
    if !stage.join("vmlinuz").is_file() || !stage.join("stage.img").is_file() {
        warn!("client {mac} - ip {ip}: Capture, but the Windows stage is not installed yet");
        return format!(
            "#!ipxe\necho The Windows stage is not on the server yet (see the server log)\n{back}"
        );
    }
    info!("client {mac} - ip {ip}: Capture (disk -> server) started");
    let srv = st.db.get_config("dhcp_server_ip", "");
    format!(
        "#!ipxe\n{FREE_IMAGES}{}kernel http://{srv}/tftp/broom-stage/vmlinuz initrd=stage.img ip=${{ip}}::${{gateway}}:${{netmask}}:::off BOOTIF=01-${{mac:hexhyp}} broom.capture=1 broom.srv={srv}\n\
         initrd http://{srv}/tftp/broom-stage/stage.img\n\
         boot\n\
         echo Capture could not start\n{back}",
        shim_line(st, "Capture").unwrap_or_default()
    )
}

/// The iPXE command line, set for a machine's next start (Devices page): `exit` there goes on with its normal boot.
fn shell_script() -> String {
    format!(
        "#!ipxe\necho Broom: iPXE shell, asked for this start in the web admin. Type exit to boot.\nshell\n{ASK_AGAIN}"
    )
}

/// Golden / action names from the query: [a-z0-9-] only (logged and echoed into the script).
/// `gw` from the query: the router the LAN's DHCP gave iPXE (the menu passes `${net0/gateway}`), IPv4 only.
fn router(q: &HashMap<String, String>) -> Option<String> {
    q.get("gw")
        .and_then(|g| g.trim().parse::<std::net::Ipv4Addr>().ok())
        .filter(|ip| !ip.is_unspecified())
        .map(|ip| ip.to_string())
}

fn word(q: &HashMap<String, String>, k: &str) -> String {
    q.get(k)
        .map_or("", String::as_str)
        .chars()
        .filter(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || *c == '-')
        .take(24)
        .collect()
}

/// The PC asks the server again, in place of the script running now (a PC that waits asks for hours: no script is
/// kept behind another).
const ASK_AGAIN: &str = "chain --autofree --replace /boot.ipxe?mac=${net0/mac}&ip=${net0/ip}\n";
/// A PC that could not boot shows why for 10 seconds before it asks again. `||`: a key that cuts the wait short
/// (Ctrl-C) must not end the script — its end would be the end of iPXE.
const PAUSE: &str = "sleep 10 ||\n";

/// The menu again after `msg` (a refused or failed diskless / maintenance boot); with no menu on the PCs it asks the
/// server again.
fn back_to_menu(st: &SharedState, msg: &str) -> String {
    if !pc_menu(st) {
        return again(msg);
    }
    let msg: String = msg
        .chars()
        .filter(|c| c.is_ascii() && *c != '$' && *c != '\n')
        .collect();
    format!("#!ipxe\necho {msg}\nsleep 5\nchain /boot.ipxe?mac=${{net0/mac}}&ip=${{net0/ip}}\n")
}

/// `msg` on the PC's screen, then it asks the server again (no menu on the PCs: a refused or failed boot).
fn again(msg: &str) -> String {
    let msg: String = msg
        .chars()
        .filter(|c| c.is_ascii() && *c != '$' && *c != '\n')
        .collect();
    format!("#!ipxe\necho {msg}\n{PAUSE}{ASK_AGAIN}")
}

/// GET /boot/diskless?golden=&mac=&ip= — a registered machine of the golden's groups boots it from the server, no disk.
pub async fn diskless(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Q,
) -> impl IntoResponse {
    let (mac, ip, m) = client(&st, &q);
    let name = word(&q, "golden");
    let want = format!("/boot/diskless?golden={name}");
    if !pc_menu(&st) && !granted(&mac, &want) {
        return script(not_granted(&mac, &ip, &want));
    }
    let Some(m) = m else {
        warn!("client {mac} - ip {ip}: diskless {name}, but not a registered machine");
        return script(back_to_menu(
            &st,
            "Diskless boot needs a registered machine with a fixed IP",
        ));
    };
    let peer = peer.ip().to_canonical().to_string();
    st.saw_pxe(&mac, Some(&peer));
    let st2 = st.clone();
    let gw = router(&q);
    let who = m.hostname.clone().unwrap_or_else(|| mac.clone());
    let peer2 = peer.clone();
    // Every machine is prepared at once, side by side (a room switched on together). Only a machine's own second
    // request waits — for its first one to end — then it is prepared again: the PC was reset meanwhile.
    let r = match crate::diskless::is_machine(&m, &peer) {
        Err(e) => Err(e),
        Ok(()) => match crate::diskless::Turn::take(&m.mac).await {
            None => Err("this machine's boot is already being prepared".to_string()),
            // The turn goes with the work: kept to its end, also when the PC hangs up before the answer.
            Some(turn) => tokio::task::spawn_blocking(move || {
                let _turn = turn;
                crate::diskless::boot_diskless(&st2, &name, &m, &peer, gw.as_deref())
            })
            .await
            .unwrap_or_else(|e| Err(e.to_string())),
        },
    };
    script(match r {
        Ok(s) => s,
        Err(e) => {
            warn!("client {mac} - ip {ip}: diskless boot refused: {e}");
            // Shown to the admin too: a PC that cannot boot (a wrong address on the LAN's DHCP, another device
            // answering for it) should not have to be found in the log.
            crate::notices::add(
                &st,
                &format!("boot:{mac}"),
                &format!("{who} ({mac}) was refused its diskless boot, asking from {peer2}: {e}"),
            );
            back_to_menu(&st, &e)
        }
    })
}

/// GET /boot/maint?golden=&do=install|boot&mac=&ip= — a golden's maintenance machine installs it from its ISO, or boots
/// it writable.
pub async fn maint(
    State(st): State<SharedState>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    Query(q): Q,
) -> impl IntoResponse {
    let (mac, ip, m) = client(&st, &q);
    let (name, what) = (word(&q, "golden"), word(&q, "do"));
    let want = format!("/boot/maint?golden={name}&do={what}");
    if !pc_menu(&st) && !granted(&mac, &want) {
        return script(not_granted(&mac, &ip, &want));
    }
    let Some(m) = m else {
        warn!("client {mac} - ip {ip}: maintenance of {name}, but not a registered machine");
        return script(back_to_menu(&st, "Maintenance needs a registered machine"));
    };
    let peer = peer.ip().to_canonical().to_string();
    st.saw_pxe(&mac, Some(&peer));
    let st2 = st.clone();
    let gw = router(&q);
    let r = tokio::task::spawn_blocking(move || {
        crate::diskless::boot_maint(&st2, &name, &what, &m, &peer, gw.as_deref())
    })
    .await
    .unwrap_or_else(|e| Err(e.to_string()));
    script(match r {
        Ok(s) => s,
        Err(e) => {
            warn!("client {mac} - ip {ip}: maintenance boot refused: {e}");
            back_to_menu(&st, &e)
        }
    })
}

/// GB of the Linux writeback partition (broomwb) on the Broom SSD — the only place this number lives: the stage and
/// the Linux hook get it on their cmdline (broom.wbgb).
const WB_GB: u64 = 30;

/// GB of the Broom SSD kept for the Linux side, from the Linux goldens that use the SSD (each machine caches all of
/// them): the writeback + their total + 5 GB slack. None → 0 (Windows gets the whole disk). Only used when a disk is
/// laid out, never to resize one.
fn linux_share_gb(golden_sizes: impl Iterator<Item = u64>) -> u64 {
    let gb: Vec<u64> = golden_sizes.map(|b| b.div_ceil(1 << 30)).collect();
    if gb.is_empty() {
        0
    } else {
        WB_GB + gb.iter().sum::<u64>() + 5
    }
}

#[derive(Clone, Debug, PartialEq)]
struct MenuImage {
    /// The text of its line.
    name: String,
    /// The URL a choice chains to (the client's mac + ip are appended).
    chain: String,
    is_default: bool,
}

/// iPXE menu script. ASCII only (the iPXE console font has no accented characters).
/// Layout (menu_ui.c, mgmt/ipxe/patches/0001-*): title left + `menu-hint` + countdown right, horizontal line,
/// list `[1] NAME`, horizontal line, `menu-footer` "left|center|right". White text on dark, selected black/white.
/// ESC → shell (technical).
/// `sb` = clients run the official signed iPXE (Secure Boot): it has no menu-hint/menu-footer, so the same info is
/// shown as non-selectable `item --gap` lines above the images instead (the cursor still starts on an image).
fn menu_script(
    images: &[MenuImage],
    timeout_s: u64,
    host: Option<&str>,
    lic: Option<i64>,
    reg: bool,
    sb: bool,
    note: Option<&str>,
) -> String {
    let mut items = String::new();
    let mut targets = String::new();
    let mut default = None;
    for (i, img) in images.iter().enumerate() {
        // By position, not by name: "win-11" and "win_11" would both become img_win_11 and boot the same target.
        let label = format!("img{}", i + 1);
        let key = if i < 9 {
            format!("--key {} ", i + 1)
        } else {
            String::new()
        };
        items.push_str(&format!("item {key}{label} [{}] {}\n", i + 1, img.name));
        // The server logs the boot and returns its script (image / golden names are URL-safe: [A-Za-z0-9_-]).
        targets.push_str(&format!(
            ":{label}\nchain {}&mac=${{net0/mac}}&ip=${{net0/ip}}&gw=${{net0/gateway}} || goto start\n\n",
            img.chain
        ));
        if img.is_default {
            default = Some(label);
        }
    }
    // No default image → no countdown (never auto-boot the wrong OS).
    let choose = match &default {
        Some(l) => format!("--default {l} --timeout {}", timeout_s * 1000),
        None => String::new(),
    };
    if images.is_empty() {
        items.push_str(
            "item --key s shell [S] iPXE shell (no image yet - upload one in the web admin)\n",
        );
    }
    // Last, never the default: this machine's disk to an image or back (owner login on its screen).
    items.push_str("item --key c capture [C] Capture / deploy this PC's disk (admin)\n");
    targets
        .push_str(":capture\nchain /boot/capture?mac=${net0/mac}&ip=${net0/ip} || goto start\n\n");
    // Windows computer name (NetBIOS): letters/digits/'-', max 15 — also safe inside the iPXE script.
    // broom-host → stage cmdline (broom.host=) → Windows sets the name when base is created.
    let host: String = host
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(15)
        .collect();
    let mut set_host = if host.is_empty() {
        String::new()
    } else {
        format!("set broom-host {host}\n")
    };
    // broom-lic → stage cmdline (broom.lic=): license key set / re-armed → base rebuilt → broom-done fetches it.
    if let Some(g) = lic {
        set_host.push_str(&format!("set broom-lic {g}\n"));
    }
    // broom-reg → broom.reg=: a machine in the Machines table may have its disk partitioned without asking.
    if reg {
        set_host.push_str("set broom-reg 1\n");
    }
    let host = if host.is_empty() {
        "not registered".into()
    } else {
        host
    };
    // One short line per field: the menu box is as wide as its longest line, so this fits any console width.
    let mut header = if sb {
        format!(
            "item --gap Host : {host}\nitem --gap IP   : ${{net0/ip}}\nitem --gap MAC  : ${{net0/mac}}\n\
             item --gap\nitem --gap Arrows/number to select, Enter to boot\nitem --gap\n"
        )
    } else {
        String::new()
    };
    // A line of server text above the choices (plain words only: it is not quoted in the script).
    if let Some(n) = note {
        let n: String = n
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || " .,:-()".contains(*c))
            .take(70)
            .collect();
        header = format!("item --gap {n}\nitem --gap\n{header}");
    }

    format!(
        "#!ipxe\n\
         cpair --foreground 7 --background 0 0 ||\n\
         cpair --foreground 7 --background 0 1 ||\n\
         cpair --foreground 0 --background 7 2 ||\n\
         cpair --foreground 7 --background 0 3 ||\n\
         set menu-hint Arrows/number to select, Enter to boot\n\
         set menu-footer Host: {host}|IP: ${{net0/ip}}|MAC: ${{net0/mac}}\n\
         {set_host}\
         :start\n\
         menu Select operating system to boot\n\
         {header}{items}\
         choose {choose} sel || goto shell\n\
         goto ${{sel}}\n\n\
         {targets}\
         :shell\n\
         echo Type 'exit' to return to menu.\n\
         shell\n\
         goto start\n"
    )
}

/// Plain words for an `echo` of the script (the text is not quoted there): no `$`, no quotes, no control characters.
fn plain(s: &str, max: usize) -> String {
    s.chars()
        .filter(|c| c.is_ascii_alphanumeric() || " .,:-()_".contains(*c))
        .take(max)
        .collect()
}

/// "Boot menu on the PCs" off — the script a PC runs after iPXE: no menu, no countdown, no shell. It boots `sel`, the one entry the server holds
/// for it; with none, or when that could not start, it shows one line (`note`) and asks the server again. ASCII only
/// (the iPXE console font has no accented characters); the same script for our own iPXE and the official signed one.
fn boot_script(
    sel: Option<&MenuImage>,
    host: Option<&str>,
    lic: Option<i64>,
    reg: bool,
    note: Option<&str>,
) -> String {
    // Windows computer name (NetBIOS): letters/digits/'-', max 15 — also safe inside the iPXE script.
    // broom-host → stage cmdline (broom.host=) → Windows sets the name when base is created.
    let host: String = host
        .unwrap_or("")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
        .take(15)
        .collect();
    let mut set = if host.is_empty() {
        String::new()
    } else {
        format!("set broom-host {host}\n")
    };
    // broom-lic → stage cmdline (broom.lic=): license key set / re-armed → base rebuilt → broom-done fetches it.
    if let Some(g) = lic {
        set.push_str(&format!("set broom-lic {g}\n"));
    }
    // broom-reg → broom.reg=: a machine in the Machines table may have its disk partitioned without asking.
    if reg {
        set.push_str("set broom-reg 1\n");
    }
    let host = if host.is_empty() {
        "not registered".into()
    } else {
        host
    };
    let head = format!("echo\necho Broom - {host} - ${{net0/ip}} - ${{net0/mac}}\n");
    match sel {
        // The server logs the boot and returns its script (image / golden names are URL-safe: [A-Za-z0-9_-]). That
        // script not starting, or failing, comes back here: said on the screen, then the server is asked again.
        Some(i) => format!(
            "#!ipxe\n{set}{head}echo {}\n\
             chain {}&mac=${{net0/mac}}&ip=${{net0/ip}}&gw=${{net0/gateway}} ||\n\
             echo It could not start: asking the server again\n\
             {PAUSE}{ASK_AGAIN}",
            plain(&i.name, 70),
            i.chain
        ),
        None => format!(
            "#!ipxe\n{set}{head}echo {}\n{PAUSE}{ASK_AGAIN}",
            plain(note.unwrap_or(NOTHING_NOTE), 70)
        ),
    }
}

#[cfg(test)]
#[path = "../tests/unit/boot.rs"]
mod tests;
