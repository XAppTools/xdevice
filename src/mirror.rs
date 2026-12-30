//! In-process CoreDevice video and input. Only the selected USB tunnel carries media.
mod hid;
mod video;
use super::ddi::Session;
use anyhow::{Context, Result, ensure};
use idevice::{
    IdeviceSocket, RsdService,
    core_device::{CoreDeviceServiceClient, display_stream::*},
    tcp::handle::AdapterHandle,
};
use plist::Value;
use tokio::{
    sync::{mpsc, watch},
    time::{Duration, timeout},
};
use uuid::Uuid;
#[derive(Debug, PartialEq)]
pub enum Input {
    Gesture {
        start: [f64; 2],
        end: [f64; 2],
        ms: u64,
    },
    Button {
        button: &'static str,
    },
    Key {
        key: String,
    },
}
#[derive(Clone, Debug, PartialEq)]
pub struct Panel {
    pub display: u32,
    pub rotation: i16,
    pub size: Option<(u32, u32)>,
    pub uuid: Option<String>,
}
impl Default for Panel {
    fn default() -> Self {
        Self {
            display: 1,
            rotation: 0,
            size: None,
            uuid: None,
        }
    }
}
#[derive(Debug, PartialEq, Clone)]
pub struct Layout {
    pub panel: Panel,
    pub stride: u32,
    pub rows: u32,
    pub width: u32,
    pub height: u32,
    pub hid: bool,
    pub indigo: bool,
}
pub struct Command {
    pub panel: Panel,
    pub input: Input,
}
pub enum Event {
    Frame(Layout, Vec<u8>),
    Sent,
    Notice(String),
    Refused(String),
    Failed(String),
}
fn select(info: &Value) -> Result<Panel> {
    let displays = info
        .as_dictionary()
        .and_then(|d| d.get("displays"))
        .and_then(Value::as_array)
        .context(xlocale::tr!("Lista schermi mancante"))?;
    let choice = displays
        .iter()
        .filter_map(Value::as_dictionary)
        .filter_map(|d| {
            let flag = |k: &str| d.get(k).and_then(Value::as_boolean) == Some(true);
            let rank = if !flag("external") && flag("active") {
                0
            } else if !flag("external")
                && d.get("backlightState")
                    .and_then(Value::as_string)
                    .is_some_and(|s| s != "off")
            {
                1
            } else if flag("primary") {
                2
            } else {
                return None;
            };
            Some((rank, d))
        })
        .min_by_key(|x| x.0);
    let Some((_, d)) = choice else {
        return Ok(Panel::default());
    };
    let size = d
        .get("currentMode")
        .and_then(Value::as_dictionary)
        .and_then(|v| v.get("size"))
        .and_then(Value::as_array)
        .and_then(|pair| {
            let n = |v: &Value| {
                v.as_unsigned_integer()
                    .map(|n| n as f64)
                    .or_else(|| v.as_real())
                    .map(|n| n.round() as u32)
                    .filter(|n| *n > 0)
            };
            Some((n(pair.first()?)?, n(pair.get(1)?)?))
        });
    Ok(Panel {
        display: d
            .get("displayId")
            .and_then(Value::as_unsigned_integer)
            .context(xlocale::tr!("ID schermo assente"))?
            .try_into()?,
        rotation: match d.get("currentOrientation").and_then(Value::as_string) {
            Some("rot90") => 90,
            Some("rot180") => 180,
            Some("rot270") => -90,
            _ => 0,
        },
        uuid: d
            .get("uniqueId")
            .and_then(Value::as_string)
            .map(str::to_owned),
        size,
    })
}
async fn panel(tunnel: &mut AdapterHandle, port: u16) -> Result<Panel> {
    let mut info = CoreDeviceServiceClient::new(tunnel.connect(port).await?).await?;
    select(
        &info
            .invoke_with_plist(
                "com.apple.coredevice.feature.getdisplayinfo",
                plist::Dictionary::new(),
            )
            .await?,
    )
}
async fn monitor(
    mut tunnel: AdapterHandle,
    port: Option<u16>,
    panels: watch::Sender<Panel>,
) -> Result<()> {
    let Some(port) = port else {
        return std::future::pending().await;
    };
    loop {
        tokio::time::sleep(Duration::from_millis(750)).await;
        let next = timeout(Duration::from_secs(3), panel(&mut tunnel, port)).await??;
        let old = panels.borrow().clone();
        if next != old {
            let changed = next.display != old.display || next.uuid != old.uuid;
            panels.send_replace(next);
            ensure!(
                !changed,
                xlocale::tr!("Schermo cambiato. Riconnessione in corso.")
            );
        }
    }
}
fn layout(panel: Panel, w: u32, h: u32, (hid, indigo): (bool, bool)) -> Layout {
    let (width, height) = match panel.size {
        Some((dw, dh)) if dw > 0 && dh > 0 => (
            dw.min(w),
            ((dh as f64 * (w as f64 / dw as f64).min(1.)).round() as u32).min(h),
        ),
        _ => (w, h),
    };
    Layout {
        panel,
        width,
        height,
        stride: w,
        rows: h,
        hid,
        indigo,
    }
}
pub async fn stream(
    serial: &str,
    commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
) -> Result<()> {
    let mut session = timeout(Duration::from_secs(10), Session::connect(serial)).await??;
    let status = timeout(Duration::from_secs(5), session.status()).await??;
    ensure!(
        status.version.is_some() && status.mounted,
        xlocale::tr!("Apri Pairing USB e monta la DDI Apple sull’iPhone.")
    );
    let mut tunnel = session.tunnel.clone();
    let mut port = session
        .rsd
        .services
        .get("com.apple.coredevice.deviceinfo")
        .map(|s| s.port);
    let initial = if let Some(p) = port {
        match timeout(Duration::from_secs(3), panel(&mut tunnel, p)).await {
            Ok(Ok(panel)) => panel,
            _ => {
                port = None;
                events
                    .send(Event::Notice(
                        xlocale::tr!("Uso lo schermo principale. Informazioni non disponibili.")
                            .into(),
                    ))
                    .await?;
                Panel::default()
            }
        }
    } else {
        Panel::default()
    };
    let connect = async {
        let socket = session
            .open(DisplayServiceClient::<IdeviceSocket>::rsd_service_name())
            .await
            .context(xlocale::tr!(
                "DisplayService assente. Verifica modalità sviluppatore e immagine iOS 27."
            ))?;
        Ok::<_, anyhow::Error>(DisplayServiceClient::new(
            CoreDeviceServiceClient::new(socket).await?,
        ))
    };
    let mut service = tokio::select! {
        _ = events.closed() => return Ok(()),
        connected = timeout(Duration::from_secs(5), connect) => connected??,
    };
    let udp = tunnel.bind_udp(0).await?;
    let session_id = Uuid::new_v4();
    let ssrc = session_id.as_u128() as u32;
    let info = CallInfoBlob {
        call_id: 0,
        client_version: 1,
        device_type: "Mac17,7".into(),
        framework_version: "2205.3.1".into(),
        os_version: "25F71".into(),
        device_name: None,
        audio_device_uid: None,
    };
    let offer = build_screen_video_offer(&Uuid::new_v4().to_string().to_uppercase(), &info, ssrc)?;
    let params = build_start_video_parameters(
        &tunnel.host_ip().to_string(),
        udp.local_port(),
        &tunnel.peer_ip().to_string(),
        50001,
        offer,
        140,
        initial.display.into(),
        session_id,
    );
    let answer = tokio::select! {
        _ = events.closed() => return Ok(()),
        started = timeout(Duration::from_secs(20),service.start_media_stream(params)) =>
            started?.context(xlocale::tr!("Avvio video fallito. Chiudi le app che usano fotocamera e microfono."))?,
    };
    let local = answer
        .as_dictionary()
        .and_then(|d| d.get("connection"))
        .and_then(Value::as_dictionary)
        .and_then(|d| d.get("streamConfig"))
        .and_then(Value::as_dictionary)
        .and_then(|d| d.get("RemoteSSRC"))
        .and_then(Value::as_unsigned_integer)
        .and_then(|v| v.try_into().ok())
        .unwrap_or(ssrc);
    let (send_panel, panels) = watch::channel(initial);
    let (send_hid, hid_state) = watch::channel((false, false));
    let (pics, mut pictures) = mpsc::channel(1);
    let (stop, shutdown) = tokio::sync::oneshot::channel();
    let hid = hid::run(
        session,
        panels.clone(),
        commands,
        events.clone(),
        send_hid,
        shutdown,
    );
    tokio::pin!(hid);
    let forward = async {
        while let Some(pic) = pictures.recv().await {
            let pic: video::Picture = pic;
            let view = layout(
                panels.borrow().clone(),
                pic.width,
                pic.height,
                *hid_state.borrow(),
            );
            if events.send(Event::Frame(view, pic.rgba)).await.is_err() {
                break;
            }
        }
        Ok(())
    };
    let (result, hid_finished) = tokio::select! {
        r = video::receive(udp,local,pics) => (r,false),
        r = monitor(tunnel,port,send_panel) => (r,false),
        r = &mut hid => (r,true),
        r = forward => (r,false),
        _ = events.closed() => (Ok(()),false),
    };
    // Let an active gesture release its contact before stopping DisplayService.
    let cleanup = if !hid_finished {
        let _ = stop.send(());
        timeout(Duration::from_secs(8), hid).await
    } else {
        Ok(Ok(()))
    };
    let stopped = timeout(Duration::from_secs(3), service.stop_media_stream()).await;
    result?;
    cleanup??;
    stopped??;
    Ok(())
}

#[test]
fn active_display_rotation_padding_and_video_only() {
    let info = plist_macro::plist!({"displays":[{"displayId":1,"primary":true},{"displayId":2,"active":true,"currentOrientation":"rot270","currentMode":{"size":[1180,30]}}]});
    let panel = select(&info).unwrap();
    assert_eq!((panel.display, panel.rotation), (2, -90));
    let view = layout(panel, 1184, 32, (false, false));
    assert_eq!((view.width, view.height), (1180, 30));
    assert!(!view.hid && !view.indigo);
}
