use super::{Command, Event, Input, Panel};
use crate::ddi::Session;
use anyhow::{Context, Result, bail, ensure};
use idevice::{
    IdeviceSocket, RsdService,
    core_device::hid::*,
    xpc::{Dictionary, RemoteXpcClient, XPCObject},
};
use tokio::{
    sync::{mpsc, watch},
    time::{Duration, Instant, sleep, sleep_until, timeout},
};

fn usages(key: &str) -> Result<Vec<KeyboardUsage>> {
    let (code, shift) = match key {
        "delete" => (42, false),
        "Return" => (40, false),
        "Right" => (79, false),
        "Left" => (80, false),
        "Down" => (81, false),
        "Up" => (82, false),
        " " => (44, false),
        _ if key.len() == 1 => {
            let c = key.as_bytes()[0];
            if c.is_ascii_alphabetic() {
                (4 + c.to_ascii_lowercase() - b'a', c.is_ascii_uppercase())
            } else {
                let base = b"1234567890-=[]\\;'\x60,./";
                let upper = b"!@#$%^&*()_+{}|:\"~<>?";
                let (i, shift) = base
                    .iter()
                    .position(|v| *v == c)
                    .map(|i| (i, false))
                    .or_else(|| upper.iter().position(|v| *v == c).map(|i| (i, true)))
                    .context(xlocale::tr!("Tasto HID USA non disponibile"))?;
                (
                    [
                        30, 31, 32, 33, 34, 35, 36, 37, 38, 39, 45, 46, 47, 48, 49, 51, 52, 53, 54,
                        55, 56,
                    ][i],
                    shift,
                )
            }
        }
        _ => bail!(xlocale::tr!("Tasto HID USA non disponibile")),
    };
    let mut keys = vec![];
    if shift {
        keys.push(KeyboardUsage::new(225)?)
    }
    keys.push(KeyboardUsage::new(code.into())?);
    Ok(keys)
}
fn point([x, y]: [f64; 2], rotation: i16) -> [u16; 2] {
    match rotation {
        90 => [y, 1. - x],
        -90 => [1. - y, x],
        180 => [1. - x, 1. - y],
        _ => [x, y],
    }
    .map(|v| (v * 65535.).round_ties_even() as u16)
}
use idevice::tcp::handle::StreamHandle;
type Universal = UniversalHidServiceClient<StreamHandle>;
type Indigo = IndigoHidClient<StreamHandle>;
struct Touch {
    client: Universal,
    surface: u64,
    keyboard: Option<MainKeyboardService>,
}
impl Touch {
    async fn connect(session: &mut Session, panel: &Panel) -> Result<Self> {
        let socket = session
            .open(UniversalHidServiceClient::<IdeviceSocket>::rsd_service_name())
            .await?;
        let mut wire = RemoteXpcClient::new(socket).await?;
        wire.do_handshake().await?;
        let mut surface = DIGITIZER_SURFACE_MAIN_TOUCHSCREEN;
        if let Some(uuid) = &panel.uuid {
            // The high-level surface list drops displayUUID, needed on multi-panel devices.
            let request = idevice::xpc!({"featureIdentifier":"com.apple.coredevice.feature.remote.universalhidservice","messageType":"Request","payload":{"connectedServices":XPCObject::Dictionary(Dictionary::new())}});
            wire.send_object(request, true).await?;
            let reply = wire.recv().await?;
            for item in reply
                .as_dictionary()
                .and_then(|d| d.get("connectedServices"))
                .and_then(plist::Value::as_array)
                .context(xlocale::tr!("Superfici HID assenti"))?
                .iter()
                .filter_map(plist::Value::as_dictionary)
            {
                if item.get("displayUUID").and_then(plist::Value::as_string) == Some(uuid) {
                    surface = item
                        .get("_ServiceID")
                        .and_then(plist::Value::as_unsigned_integer)
                        .context(xlocale::tr!("ID HID assente"))?;
                    break;
                }
            }
        }
        Ok(Self {
            client: Universal::new(wire),
            surface,
            keyboard: None,
        })
    }
    async fn report(&mut self, state: u8, p: [u16; 2]) -> Result<()> {
        self.client
            .send_report(
                self.surface,
                build_touchscreen_report(state, p[0], p[1], None),
            )
            .await?;
        Ok(())
    }
    async fn gesture(
        &mut self,
        start: [f64; 2],
        end: [f64; 2],
        ms: u64,
        panels: &watch::Receiver<Panel>,
    ) -> Result<()> {
        let rotation = panels.borrow().rotation;
        let mut pos = point(start, rotation);
        let duration = Duration::from_millis(ms.max(50));
        let steps = if start == end {
            1
        } else {
            ((ms.max(50) * 60 + 500) / 1000).max(2) as u32
        };
        let begin = Instant::now();
        let sent: Result<()> = async {
            self.report(TOUCHSCREEN_STATE_CONTACT, pos).await?;
            for step in 1..=steps {
                sleep_until(begin + duration * step / steps).await;
                ensure!(
                    !panels.has_changed()?,
                    xlocale::tr!("Schermo cambiato durante il gesto")
                );
                if start != end {
                    pos = point(
                        std::array::from_fn(|i| {
                            start[i] + (end[i] - start[i]) * step as f64 / steps as f64
                        }),
                        rotation,
                    );
                    self.report(TOUCHSCREEN_STATE_CONTACT, pos).await?;
                }
            }
            Ok(())
        }
        .await;
        self.report(TOUCHSCREEN_STATE_RELEASE, pos).await?;
        sent
    }
    async fn key(&mut self, keys: Vec<KeyboardUsage>) -> Result<()> {
        if self.keyboard.is_none() {
            self.keyboard = Some(self.client.create_main_keyboard().await?)
        }
        let keyboard = self
            .keyboard
            .as_mut()
            .context(xlocale::tr!("Tastiera assente"))?;
        let sent = self.client.set_main_keyboard_usages(keyboard, keys).await;
        self.client.reset_main_keyboard(keyboard).await?;
        sent?;
        Ok(())
    }
}
async fn press(client: &mut Indigo, name: &str) -> Result<()> {
    let code = match name {
        "home" => 0x40,
        "lock" => 0x30,
        "volume-up" => 0xe9,
        "volume-down" => 0xea,
        "mute" => 0xe2,
        "siri" => 0xcf,
        _ => bail!(xlocale::tr!("Pulsante non disponibile")),
    };
    let sent = client.send_button(12, code, ButtonState::Down).await;
    sleep(Duration::from_millis(if name == "siri" {
        1000
    } else {
        50
    }))
    .await;
    client.send_button(12, code, ButtonState::Up).await?;
    sent?;
    Ok(())
}
pub async fn run(
    mut session: Session,
    mut panels: watch::Receiver<Panel>,
    mut commands: mpsc::Receiver<Command>,
    events: mpsc::Sender<Event>,
    available: watch::Sender<(bool, bool)>,
    mut shutdown: tokio::sync::oneshot::Receiver<()>,
) -> Result<()> {
    sleep(Duration::from_millis(500)).await;
    let panel = panels.borrow_and_update().clone();
    let mut touch = timeout(Duration::from_secs(3), Touch::connect(&mut session, &panel))
        .await
        .ok()
        .and_then(Result::ok);
    let mut buttons = timeout(Duration::from_secs(3), async {
        let socket = session
            .open(IndigoHidClient::<IdeviceSocket>::rsd_service_name())
            .await?;
        let mut wire = RemoteXpcClient::new(socket).await?;
        wire.do_handshake().await?;
        Ok::<_, anyhow::Error>(Indigo::new(wire))
    })
    .await
    .ok()
    .and_then(Result::ok);
    available.send_replace((touch.is_some(), buttons.is_some()));
    if touch.is_none() {
        events
            .send(Event::Notice(
                xlocale::tr!("HID non disponibile. Video attivo.").into(),
            ))
            .await?
    }
    loop {
        let cmd = tokio::select! {
            biased;
            _ = &mut shutdown => break,
            next = commands.recv() => match next {Some(cmd)=>cmd,None=>break},
        };
        let current = panels.borrow_and_update().clone();
        if cmd.panel != current {
            events
                .send(Event::Refused(
                    xlocale::tr!("Schermo cambiato. Riprova.").into(),
                ))
                .await?;
            continue;
        }
        let button = matches!(cmd.input, Input::Button { .. });
        let mut keyboard = None;
        let valid = match &cmd.input {
            Input::Gesture { start, end, ms } => {
                *ms <= 5000 && start.iter().chain(end).all(|n| (0.0..=1.0).contains(n))
            }
            Input::Key { key } => {
                keyboard = usages(key).ok();
                keyboard.is_some()
            }
            _ => true,
        };
        if !valid
            || if button {
                buttons.is_none()
            } else {
                touch.is_none()
            }
        {
            events
                .send(Event::Refused(
                    xlocale::tr!("Comando o servizio HID non disponibile.").into(),
                ))
                .await?;
            continue;
        }
        let sent = timeout(Duration::from_secs(7), async {
            match cmd.input {
                Input::Button { button } => press(buttons.as_mut().unwrap(), button).await,
                Input::Gesture { start, end, ms } => {
                    touch
                        .as_mut()
                        .unwrap()
                        .gesture(start, end, ms, &panels)
                        .await
                }
                Input::Key { .. } => touch.as_mut().unwrap().key(keyboard.unwrap()).await,
            }
        })
        .await;
        let event = match sent {
            Ok(Ok(())) => Event::Sent,
            _ if panels.has_changed().unwrap_or(true) => {
                Event::Refused(xlocale::tr!("Schermo cambiato.").into())
            }
            _ => {
                if button {
                    buttons = None
                } else {
                    touch = None
                };
                available.send_replace((touch.is_some(), buttons.is_some()));
                Event::Failed(xlocale::tr!("HID interrotto. Riconnetti il dispositivo.").into())
            }
        };
        if events.send(event).await.is_err() {
            break;
        }
    }
    if let Some(Touch {
        mut client,
        keyboard: Some(mut k),
        ..
    }) = touch
    {
        client.remove_main_keyboard(&mut k).await?
    }
    Ok(())
}

#[test]
fn us_keyboard_and_rotated_touch() {
    assert_eq!(
        usages("A")
            .unwrap()
            .iter()
            .map(|k| k.raw())
            .collect::<Vec<_>>(),
        [225, 4]
    );
    assert_eq!(usages("?").unwrap()[1].raw(), 56);
    assert!(usages("è").is_err());
    assert_eq!(point([0., 0.], 90), [0, 65535]);
    assert_eq!(point([1., 0.5], 90), [32768, 0]);
    assert_eq!(point([0., 1.], -90), [0, 0]);
    assert_eq!(point([0., 1.], 180), [65535, 0]);
}
