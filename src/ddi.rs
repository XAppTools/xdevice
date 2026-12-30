//! DDI extraction, verification and explicit, version-bound changes.
mod image;
use anyhow::{Context, Result, bail, ensure};
use idevice::{
    IdeviceService, IdeviceSocket, RsdService,
    core_device_proxy::CoreDeviceProxy,
    cryptexd::{Cryptex1Assets, CryptexInstallRequest, CryptexdClient, InstalledCryptex},
    mobile_image_mounter::ImageMounter,
    provider::UsbmuxdProvider,
    rsd::RsdHandshake,
    tcp::handle::{AdapterHandle, StreamHandle},
    usbmuxd::{Connection, UsbmuxdAddr, UsbmuxdConnection},
};
use plist::{Dictionary, Value};
use std::{path::PathBuf, time::Duration};
const DDI: &str = "com.apple.MobileAsset.DDI";

#[derive(Clone, Debug, PartialEq)]
pub struct Device {
    pub version: Option<String>,
    pub mounted: bool,
}
pub struct Image {
    pub path: PathBuf,
    pub digest: Option<String>,
}
impl Image {
    async fn load(self) -> Result<(String, Cryptex1Assets)> {
        tokio::task::spawn_blocking(move || {
            let (m, f) = image::read(&self.path, self.digest.as_deref())?;
            image::assets(&m, f)
        })
        .await?
    }
    pub async fn inspect(self, output: Option<PathBuf>) -> Result<String> {
        tokio::time::timeout(Duration::from_secs(30), async move {
            if let Some(out) = output {
                tokio::task::spawn_blocking(move || {
                    let (m, f) = image::read(&self.path, self.digest.as_deref())?;
                    image::personalized(&m, f, &out)
                })
                .await?
            } else {
                Ok(self.load().await?.0)
            }
        })
        .await
        .context(xlocale::tr!("Tempo DDI scaduto"))?
    }
}
pub(crate) struct Session {
    provider: UsbmuxdProvider,
    pub tunnel: AdapterHandle,
    pub rsd: RsdHandshake,
}
impl Session {
    pub async fn connect(serial: &str) -> Result<Self> {
        let devices = UsbmuxdConnection::default().await?.get_devices().await?;
        let mut matches = devices
            .into_iter()
            .filter(|d| matches!(d.connection_type, Connection::Usb) && d.udid == serial);
        let device = matches
            .next()
            .context(xlocale::tr!("Ricollega l’iPhone selezionato via USB"))?;
        ensure!(
            !serial.is_empty() && matches.next().is_none(),
            xlocale::tr!("Ambiguous USB identifier")
        );
        let provider = device.to_provider(
            UsbmuxdAddr::from_env_var().unwrap_or_default(),
            "XApp Signer",
        );
        let proxy = CoreDeviceProxy::connect(&provider).await?;
        let port = proxy.tunnel_info().server_rsd_port;
        let mut tunnel = proxy.create_software_tunnel()?.to_async_handle();
        let rsd = RsdHandshake::new(tunnel.connect(port).await?).await?;
        let prop = |k: &str| rsd.properties.get(k).and_then(Value::as_string);
        ensure!(
            prop("UniqueDeviceID") == Some(serial)
                && prop("OSVersion")
                    .and_then(|v| v.split('.').next()?.parse::<u32>().ok())
                    .is_some_and(|v| v >= 27),
            xlocale::tr!("Verifica l’iPhone selezionato e la versione iOS")
        );
        Ok(Self {
            provider,
            tunnel,
            rsd,
        })
    }
    pub async fn open(&mut self, name: std::borrow::Cow<'static, str>) -> Result<StreamHandle> {
        let port = self
            .rsd
            .services
            .get(name.as_ref())
            .with_context(|| xlocale::tr!("Servizio USB assente: {name}",))?
            .port;
        Ok(self.tunnel.connect(port).await?)
    }
    async fn client(&mut self) -> Result<CryptexdClient<StreamHandle>> {
        let socket = self
            .open(CryptexdClient::<IdeviceSocket>::rsd_service_name())
            .await?;
        Ok(CryptexdClient::new(socket).await?)
    }
    pub async fn status(&mut self) -> Result<Device> {
        let installed = self.client().await?.copy_installed().await?;
        let mounts = ImageMounter::connect(&self.provider)
            .await?
            .copy_devices()
            .await?;
        Device::from_reports(installed, mounts)
    }
}

impl Device {
    fn from_reports(installed: Vec<InstalledCryptex>, mounts: Vec<Value>) -> Result<Self> {
        let mut versions = installed
            .into_iter()
            .filter(|i| i.identifier == DDI)
            .map(|i| i.version);
        let version = versions.next();
        ensure!(
            versions.next().is_none() && version.as_ref().is_none_or(|s| !s.is_empty()),
            xlocale::tr!("Stato DDI ambiguo")
        );
        let mut mounted = None;
        for entry in mounts {
            let row = entry
                .as_dictionary()
                .context(xlocale::tr!("Voce CopyDevices non valida"))?;
            if row.get("MountPath").and_then(Value::as_string) == Some("/System/Developer") {
                ensure!(mounted.is_none(), xlocale::tr!("Montaggio DDI ambiguo"));
                mounted = Some(
                    row.get("IsMounted")
                        .and_then(Value::as_boolean)
                        .context(xlocale::tr!("Stato di montaggio DDI assente"))?,
                );
            }
        }
        Ok(Device {
            version,
            mounted: mounted.unwrap_or(false),
        })
    }
}

pub enum Action {
    Status,
    Remove(String),
    Install(String, Image),
}
pub async fn device(serial: &str, action: Action) -> Result<Device> {
    let limit = if matches!(action, Action::Status) {
        30
    } else {
        150
    };
    tokio::time::timeout(Duration::from_secs(limit), async {
        let (expected, assets) = match action {
            Action::Status => (None, None),
            Action::Remove(v) => (Some(v), None),
            Action::Install(v, image) => {
                let (version, a) = image.load().await?;
                ensure!(
                    v == version,
                    xlocale::tr!("Versione locale cambiata. Ripeti la verifica.")
                );
                (Some(v), Some(a))
            }
        };
        let mut session = Session::connect(serial).await?;
        apply(&mut session, expected, assets).await
    })
    .await
    .context(xlocale::tr!(
        "Tempo DDI scaduto. Aggiorna lo stato del dispositivo."
    ))?
}

trait Cryptex {
    async fn current(&mut self) -> Result<Device>;
    async fn prepare(&mut self, assets: Cryptex1Assets) -> Result<CryptexInstallRequest>;
    async fn install(&mut self, request: CryptexInstallRequest) -> Result<()>;
    async fn remove(&mut self, version: &str) -> Result<()>;
}
impl Cryptex for Session {
    async fn current(&mut self) -> Result<Device> {
        self.status().await
    }
    async fn prepare(&mut self, a: Cryptex1Assets) -> Result<CryptexInstallRequest> {
        let ids = self
            .client()
            .await?
            .read_personalization_identifiers()
            .await?;
        ensure!(
            ids.get("img4_chip_clas")
                .is_none_or(|v| v.as_unsigned_integer() == Some(0xf2)),
            xlocale::tr!("Dispositivo non compatibile con iOS")
        );
        let nonce = self
            .client()
            .await?
            .cryptex_nonce(a.nonce_domain()?)
            .await?;
        let properties = a.cryptex1_properties()?;
        let signed = ticket(&a.build_identity, &ids, &nonce).await?;

        Ok(CryptexInstallRequest::new(
            a.image,
            a.trustcache,
            signed,
            a.info,
            a.volumehash,
            properties,
        ))
    }
    async fn install(&mut self, request: CryptexInstallRequest) -> Result<()> {
        Ok(self.client().await?.install(request).await?)
    }
    async fn remove(&mut self, version: &str) -> Result<()> {
        Ok(self.client().await?.uninstall(DDI, Some(version)).await?)
    }
}
async fn apply(
    session: &mut impl Cryptex,
    expected: Option<String>,
    assets: Option<Cryptex1Assets>,
) -> Result<Device> {
    let before = session.current().await?;
    let Some(expected) = expected else {
        return Ok(before);
    };
    ensure!(!expected.is_empty(), xlocale::tr!("Versione DDI assente"));
    if let Some(a) = assets {
        ensure!(
            before.version.is_none() && !before.mounted,
            xlocale::tr!("Immagine già presente")
        );
        let signed = session.prepare(a).await?;
        ensure!(
            session.current().await? == before,
            xlocale::tr!("Stato DDI cambiato. Ripeti la verifica.")
        );
        session.install(signed).await?;
        let after = session.current().await?;
        ensure!(
            after.version.as_ref() == Some(&expected) && after.mounted,
            xlocale::tr!("Versione o montaggio DDI non verificati.")
        );
        Ok(after)
    } else {
        ensure!(
            before.version.as_ref() == Some(&expected),
            xlocale::tr!("Versione sull’iPhone cambiata. Ripeti la verifica.")
        );
        session.remove(&expected).await?;
        let after = session.current().await?;
        ensure!(
            after.version.is_none(),
            xlocale::tr!("Rimozione DDI non verificata")
        );
        Ok(after)
    }
}
async fn ticket(identity: &Dictionary, ids: &Dictionary, nonce: &[u8]) -> Result<Vec<u8>> {
    // Use idevice's typed TSS fields but send only the Cryptex request via HTTPS.
    let mut request = idevice::tss::TSSRequest::new();
    request.add_cryptex1_tags(identity, ids, nonce)?;
    let mut fields = Dictionary::new();
    for key in [
        "@HostPlatformInfo",
        "@VersionInfo",
        "@UUID",
        "@Cryptex1,Ticket",
        "Cryptex1,ChipID",
        "Cryptex1,ProductClass",
        "Cryptex1,Type",
        "Cryptex1,SubType",
        "Cryptex1,UseProductClass",
        "Cryptex1,NonceDomain",
        "Cryptex1,Version",
        "Cryptex1,PreauthorizationVersion",
        "Cryptex1,Nonce",
        "Cryptex1,ProductionMode",
        "Cryptex1,UDID",
        "Cryptex1,UniqueTagList",
    ] {
        fields.insert(
            key.into(),
            request
                .remove(key)
                .with_context(|| xlocale::tr!("Parametro TSS assente: {key}",))?,
        );
    }
    for key in identity
        .get("Manifest")
        .and_then(Value::as_dictionary)
        .context(xlocale::tr!("Manifesto assente"))?
        .keys()
    {
        if key.starts_with("Cryptex1,")
            && let Some(v) = request.remove(key)
        {
            fields.insert(key.clone(), v);
        }
    }
    let mut body = Vec::new();
    plist::to_writer_xml(&mut body, &fields)?;
    let mut response = reqwest::Client::builder()
        .https_only(true)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()?
        .post("https://gs.apple.com/TSS/controller?action=2")
        .header("Content-Type", "text/xml")
        .header("User-Agent", "InetURL/1.0")
        .body(body)
        .send()
        .await?;
    ensure!(
        response.status() == reqwest::StatusCode::OK,
        xlocale::tr!("Firma DDI rifiutata da Apple")
    );
    let mut bytes = Vec::new();
    while let Some(chunk) = response.chunk().await? {
        ensure!(
            bytes.len() + chunk.len() <= 4 * 1024 * 1024,
            xlocale::tr!("Risposta TSS troppo grande")
        );
        bytes.extend_from_slice(&chunk)
    }
    parse_ticket(&bytes)
}
fn parse_ticket(bytes: &[u8]) -> Result<Vec<u8>> {
    let body = bytes
        .strip_prefix(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=")
        .context(xlocale::tr!("Firma DDI rifiutata da Apple"))?;
    let mut d: Dictionary = plist::from_bytes(body)?;
    for key in ["Cryptex1,Ticket", "ApImg4Ticket"] {
        if let Some(Value::Data(ticket)) = d.remove(key)
            && !ticket.is_empty()
        {
            return Ok(ticket);
        }
    }
    bail!(xlocale::tr!("Ticket Apple mancante"))
}
#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    struct Fake {
        states: VecDeque<Device>,
        calls: Vec<&'static str>,
    }
    fn state(v: Option<&str>, mounted: bool) -> Device {
        Device {
            version: v.map(String::from),
            mounted,
        }
    }
    #[test]
    fn cryptex_status_requires_one_unambiguous_ddi() {
        let entry = |id: &str, version: &str| InstalledCryptex {
            identifier: id.into(),
            version: version.into(),
        };
        let other = entry("other", "1");
        let ddi = entry(DDI, "27.3.47.0");
        assert_eq!(
            Device::from_reports(vec![other.clone()], vec![]).unwrap(),
            state(None, false)
        );
        assert_eq!(
            Device::from_reports(vec![other, ddi.clone()], vec![]).unwrap(),
            state(Some("27.3.47.0"), false)
        );
        assert!(Device::from_reports(vec![ddi.clone(), ddi], vec![]).is_err());
        assert!(Device::from_reports(vec![entry(DDI, "")], vec![]).is_err());
    }
    #[test]
    fn developer_mount_requires_explicit_live_flag() {
        let mount = |path: &str, flag: Value| {
            let mut row = Dictionary::new();
            row.insert("MountPath".into(), path.into());
            row.insert("IsMounted".into(), flag);
            Value::Dictionary(row)
        };
        let check = |mounts| {
            Device::from_reports(
                vec![InstalledCryptex {
                    identifier: DDI.into(),
                    version: "27.3.47.0".into(),
                }],
                mounts,
            )
        };
        let path = "/System/Developer";
        let live = mount(path, true.into());
        assert!(check(vec![live.clone()]).unwrap().mounted);
        assert!(
            !check(vec![
                mount("/other", true.into()),
                mount(path, false.into())
            ])
            .unwrap()
            .mounted
        );
        assert!(check(vec![mount(path, "true".into())]).is_err());
        assert!(check(vec![live.clone(), live]).is_err());
    }
    fn assets() -> Cryptex1Assets {
        Cryptex1Assets::from_parts(vec![1], vec![2], vec![3], vec![4], Dictionary::new())
    }
    impl Cryptex for Fake {
        async fn current(&mut self) -> Result<Device> {
            self.states.pop_front().context("unexpected query")
        }
        async fn prepare(&mut self, a: Cryptex1Assets) -> Result<CryptexInstallRequest> {
            self.calls.push("ticket");
            Ok(CryptexInstallRequest::new(
                a.image,
                a.trustcache,
                vec![42],
                a.info,
                a.volumehash,
                Default::default(),
            ))
        }
        async fn install(&mut self, r: CryptexInstallRequest) -> Result<()> {
            assert_eq!(r.im4m, [42]);
            self.calls.push("install");
            Ok(())
        }
        async fn remove(&mut self, v: &str) -> Result<()> {
            assert_eq!(v, "1");
            self.calls.push("remove");
            Ok(())
        }
    }
    #[tokio::test]
    async fn read_only_and_version_bound_removal() {
        let ready = state(Some("1"), true);
        let mut f = Fake {
            states: [
                ready.clone(),
                state(Some("2"), false),
                ready.clone(),
                ready.clone(),
                state(None, false),
            ]
            .into(),
            calls: vec![],
        };
        assert_eq!(apply(&mut f, None, None).await.unwrap(), ready);
        assert!(apply(&mut f, Some("1".into()), None).await.is_err());
        assert!(
            apply(&mut f, Some("1".into()), Some(assets()))
                .await
                .is_err()
        );
        assert!(f.calls.is_empty());
        assert_eq!(
            apply(&mut f, Some("1".into()), None).await.unwrap(),
            state(None, false)
        );
        assert_eq!(f.calls, ["remove"]);
    }
    #[tokio::test]
    async fn recheck_after_signing_and_verify_mount() {
        for (changed, mounted) in [(true, false), (false, false), (false, true)] {
            let empty = state(None, false);
            let mut f = Fake {
                states: [
                    empty.clone(),
                    if changed {
                        state(Some("2"), true)
                    } else {
                        empty
                    },
                    state(Some("1"), mounted),
                ]
                .into(),
                calls: vec![],
            };
            let result = apply(&mut f, Some("1".into()), Some(assets())).await;
            assert_eq!(result.is_ok(), mounted && !changed);
            assert_eq!(f.calls.contains(&"install"), !changed);
        }
    }
    #[test]
    fn tss_requires_success_and_nonempty_ticket() {
        let mut response = b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=".to_vec();
        let data = plist_macro::plist!({"Cryptex1,Ticket":Value::Data(vec![42])});
        plist::to_writer_xml(&mut response, &data).unwrap();
        assert_eq!(parse_ticket(&response).unwrap(), [42]);
        response[7] = b'1';
        assert!(parse_ticket(&response).is_err());
        assert!(parse_ticket(b"STATUS=0&MESSAGE=SUCCESS&REQUEST_STRING=").is_err());
    }
}
