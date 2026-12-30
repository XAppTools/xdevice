use anyhow::{Context, Result, ensure};
use idevice::{core_device::display_stream::*, tcp::handle::UdpSocketHandle};
use rust_h265::{DecodeLimits, Decoder, Frame, PixelData, parse_annex_b};
use tokio::{
    sync::mpsc,
    time::{Duration, Instant},
};

pub struct Picture {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}
fn rgba(f: Frame) -> Result<Picture> {
    let (width, height) = (f.width, f.height);
    ensure!(
        (1..=8192).contains(&width)
            && (1..=8192).contains(&height)
            && width * height <= 24 * 1024 * 1024,
        xlocale::tr!("Dimensioni video non valide")
    );
    ensure!(
        matches!(f.chroma_format_idc, 1 | 3) && matches!(f.bit_depth, 8 | 10 | 12),
        xlocale::tr!("Formato HEVC non supportato")
    );
    let shift = if f.chroma_format_idc == 1 { 1 } else { 0 };
    let (w, h) = (width as usize, height as usize);
    let cw = (w + shift) >> shift;
    ensure!(
        f.y.len() == w * h && f.u.len() == cw * ((h + shift) >> shift) && f.v.len() == f.u.len(),
        xlocale::tr!("Piano HEVC incompleto")
    );
    let sample = |data: &PixelData, i| match data {
        PixelData::U8(v) => v[i] as i32,
        PixelData::U16(v) => (v[i] >> (f.bit_depth - 8)) as i32,
    };
    let mut rgba = Vec::with_capacity(w * h * 4);
    for row in 0..h {
        for col in 0..w {
            let uv = (row >> shift) * cw + (col >> shift);
            let y = (sample(&f.y, row * w + col) - 16) * 298 + 128;
            let u = sample(&f.u, uv) - 128;
            let v = sample(&f.v, uv) - 128;
            let rgb = |c: i32| ((y + c) >> 8).clamp(0, 255) as u8;
            rgba.extend_from_slice(&[rgb(459 * v), rgb(-55 * u - 136 * v), rgb(541 * u), 255]);
        }
    }
    Ok(Picture {
        width,
        height,
        rgba,
    })
}
fn decoder() -> Decoder {
    Decoder::with_limits(DecodeLimits {
        max_picture_pixels: 24 * 1024 * 1024,
        ..Default::default()
    })
}
fn decode(dec: &mut Decoder, mut bytes: Vec<u8>) -> Result<Option<Picture>> {
    // Close the access unit even when the screen stops changing.
    bytes.extend_from_slice(&[0, 0, 0, 1, 0x46, 1, 0x50]);
    let mut last = None;
    for nal in parse_annex_b(&bytes) {
        if let Some(f) = dec.decode_nal(&nal)? {
            last = Some(f)
        }
    }
    last.map(rgba).transpose()
}
pub async fn receive(socket: UdpSocketHandle, our: u32, tx: mpsc::Sender<Picture>) -> Result<()> {
    let mut dep = HevcDepacketizer::new();
    let mut dec = decoder();
    let mut last = Instant::now();
    let mut beat = tokio::time::interval(Duration::from_millis(500));
    let mut peer = None;
    let mut seq = 0;
    let mut frames = 0u16;
    let mut fir = 0u8;
    let mut bytes = 0usize;
    let start = Instant::now();
    loop {
        let datagram = tokio::select! {
            _ = tx.closed() => return Ok(()),
            _ = beat.tick() => {
                if let Some((port,ssrc)) = peer {
                    let clock = start.elapsed().as_millis() as u16;
                    socket.send_to(port, build_rctl(our,clock,frames,seq).to_vec()).await?;
                    let report = if last.elapsed() > Duration::from_secs(1) {
                        fir = fir.wrapping_add(1);
                        build_keyframe_request(our,"XApp",ssrc,&[],fir)
                    } else {
                        build_liveness(our,"XApp",&[])
                    };
                    socket.send_to(port,report).await?;
                }
                continue
            },
            d = socket.recv() => d?
        };
        if is_rtcp(&datagram.data) {
            continue;
        }
        let Some(packet) = RtpPacket::parse(&datagram.data) else {
            continue;
        };
        // The idevice offer assigns 100 to HEVC and 123 to AVC.
        if packet.version != 2 || packet.payload_type != 100 {
            continue;
        }
        peer = Some((datagram.source_port, packet.ssrc));
        seq = packet.sequence_number;
        bytes += packet.payload.len();
        ensure!(
            bytes <= 32 * 1024 * 1024,
            xlocale::tr!("Unità HEVC troppo grande")
        );
        dep.push(seq, packet.timestamp, packet.payload);
        if !packet.marker {
            continue;
        }
        frames = frames.wrapping_add(1);
        socket
            .send_to(datagram.source_port, build_frame_ack(our, packet.timestamp))
            .await?;
        let raw = dep.take_output();
        if raw.is_empty() || !dep.has_parameter_sets() {
            continue;
        }
        bytes = 0;
        let (next, result) = tokio::task::spawn_blocking(move || {
            let result = decode(&mut dec, raw);
            (dec, result)
        })
        .await?;
        dec = next;
        match result {
            Ok(Some(pic)) => {
                last = Instant::now();
                tx.send(pic).await.context(xlocale::tr!("Schermo chiuso"))?;
            }
            Ok(None) => {}
            Err(e) => {
                if last.elapsed() > Duration::from_secs(5) {
                    return Err(e.context(xlocale::tr!("Decodifica HEVC")));
                }
                dec = decoder();
                fir = fir.wrapping_add(1);
                socket
                    .send_to(
                        datagram.source_port,
                        build_keyframe_request(our, "XApp", packet.ssrc, &[], fir),
                    )
                    .await?;
            }
        }
    }
}

#[test]
fn decode_red_usb_frame_without_hid() {
    // 64×64 solid red, encoded locally with libx265 (Y=81, U=90, V=240).
    let mut dep = HevcDepacketizer::new();
    for (i, nal) in [
        "40010c01ffff01600000030090000003000003001eba0240",
        "42010101600000030090000003000003001ea020810596e92930b9a020000003002000000303c1",
        "4401c0718112",
        "2801ade0c7a7ff86abffbae29775b23ef2fe",
    ]
    .iter()
    .enumerate()
    {
        let mut packet = vec![128, 100, 0, i as u8, 0, 0, 0, 1, 0, 0, 0, 2];
        if i == 3 {
            packet[1] |= 128
        }
        packet.extend(hex::decode(nal).unwrap());
        let rtp = RtpPacket::parse(&packet).unwrap();
        dep.push(rtp.sequence_number, rtp.timestamp, rtp.payload);
    }
    let pic = decode(&mut decoder(), dep.take_output()).unwrap().unwrap();
    assert_eq!(
        (pic.width, pic.height, pic.rgba.len()),
        (64, 64, 64 * 64 * 4)
    );
    assert!(
        pic.rgba
            .as_chunks::<4>()
            .0
            .iter()
            .all(|p| p[0] > 240 && p[2] < 12 && p[3] == 255)
    );
}
