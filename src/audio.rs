//! I2S audio streaming for the ESP32-S3-BOX-3 codec chain.
//!
//! Capture: ES7210 ADC → I2S RX → 100 ms mono chunks → [`MIC_CHANNEL`].
//! Playback: [`PLAYBACK`] ring buffer → I2S TX → ES8311 DAC → speaker.
//!
//! The box has no acoustic echo cancellation, so the microphone is replaced by
//! silence while the model speaks (plus a short tail) to keep the model from
//! hearing and interrupting itself.

use core::sync::atomic::Ordering;

use alloc::vec::Vec;
use embassy_executor::Spawner;
use embassy_time::Timer;
use esp_hal::dma::{DmaRxStreamBuf, DmaTxStreamBuf};
use esp_hal::gpio::Output;
use esp_hal::i2c::master::I2c;
use esp_hal::i2s::master::{I2s, I2sRxDmaTransfer, I2sTxDmaTransfer, TdmConfig};
use esp_hal::time::{Duration, Instant, Rate};

use crate::app::{
    MIC_CHANNEL, MIC_ENABLED, MODEL_SPEAKING, PLAYBACK, SAMPLE_RATE_HZ, SPEECH_LEVEL,
};
use crate::println;

/// RX holds about half a second. A shorter buffer stops the DMA (and used to panic the
/// audio task) when the executor is busy decoding model audio.
const RX_BUF_BYTES: usize = 32 * 1024;
const TX_BUF_BYTES: usize = 16 * 1024;
/// Stereo-frame multiple. Small chunks return descriptors to the DMA often.
const DMA_CHUNK_BYTES: usize = 1024;
/// 100 ms of 16-bit mono audio.
const MIC_CHUNK_BYTES: usize = SAMPLE_RATE_HZ as usize / 10 * 2;
/// Keeps the mic muted after playback ends; covers the DMA buffer latency and room echo.
const ECHO_TAIL: Duration = Duration::from_millis(500);
/// Room noise at the ES7210's gain stays above the Live API's speech detector, so a
/// turn never closes. Samples under this become silence; louder ones open the gate.
const NOISE_GATE: u16 = 600;
/// Passed through after the last loud sample so word endings are not clipped.
const HANGOVER_SAMPLES: u32 = SAMPLE_RATE_HZ / 4;

/// Configures the ES7210 (mics) and ES8311 (speaker) codecs.
pub fn init_codecs(i2c: &mut I2c<'_, esp_hal::Blocking>) {
    init_es7210(i2c);
    init_es8311(i2c);
}

/// Spawns the I2S capture and playback task.
pub fn spawn(spawner: &Spawner) {
    spawner.spawn(handle_i2s().unwrap());
}

#[embassy_executor::task]
async fn handle_i2s() {
    let mut pa_ctrl = Output::new(
        unsafe { esp_hal::peripherals::GPIO46::steal() },
        esp_hal::gpio::Level::Low,
        esp_hal::gpio::OutputConfig::default(),
    );
    pa_ctrl.set_high();

    let dma_channel = unsafe { esp_hal::peripherals::DMA_CH1::steal() };

    let rx_buf = esp_hal::dma_rx_stream_buffer!(RX_BUF_BYTES, DMA_CHUNK_BYTES);
    let mut tx_buf = esp_hal::dma_tx_stream_buffer!(TX_BUF_BYTES, DMA_CHUNK_BYTES);
    tx_buf.push_with(|buf| {
        buf.fill(0);
        buf.len()
    });

    let i2s = I2s::new(
        unsafe { esp_hal::peripherals::I2S0::steal() },
        dma_channel,
        TdmConfig::new_tdm_philips()
            .with_signal_loopback(true)
            .with_sample_rate(Rate::from_hz(SAMPLE_RATE_HZ))
            .with_data_format(esp_hal::i2s::master::DataFormat::Data16Channel16)
            .with_channels(esp_hal::i2s::master::Channels::STEREO),
    )
    .unwrap()
    .into_async()
    .with_mclk(unsafe { esp_hal::peripherals::GPIO2::steal() });

    let i2s_tx = i2s
        .i2s_tx
        .with_bclk(unsafe { esp_hal::peripherals::GPIO17::steal() })
        .with_ws(unsafe { esp_hal::peripherals::GPIO45::steal() })
        .with_dout(unsafe { esp_hal::peripherals::GPIO15::steal() })
        .build();

    let i2s_rx = i2s
        .i2s_rx
        .with_din(unsafe { esp_hal::peripherals::GPIO16::steal() })
        .build();

    embassy_futures::join::join(
        handle_i2s_rx(i2s_rx.read(rx_buf).unwrap()),
        handle_i2s_tx(i2s_tx.write(tx_buf).unwrap()),
    )
    .await;
}

fn init_es7210(i2c: &mut I2c<'_, esp_hal::Blocking>) {
    let es7210 = es7210::Es7210::new(0x40);
    let codec_cfg = es7210::CodecConfig {
        sample_rate_hz: SAMPLE_RATE_HZ,
        mclk_ratio: 256,
        i2s_format: es7210::I2sFormat::I2S,
        bit_width: es7210::I2sBits::Bits16,
        mic_bias: es7210::MicBias::V2_87,
        mic_gain: es7210::MicGain::Gain30dB,
        tdm_enable: false,
    };
    es7210.config_codec(i2c, &codec_cfg).unwrap();
    es7210.gain_set(i2c, 20).unwrap();
    es7210.set_mute(i2c, false).unwrap();
}

fn init_es8311(i2c: &mut I2c<'_, esp_hal::Blocking>) {
    let es8311 = es8311::Es8311::new(0x18);
    let clock_cfg = es8311::ClockConfig {
        mclk_inverted: false,
        sclk_inverted: false,
        mclk_from_mclk_pin: true,
        mclk_frequency: 256 * SAMPLE_RATE_HZ,
        sample_frequency: SAMPLE_RATE_HZ,
    };
    let mut delay = esp_hal::delay::Delay::new();
    es8311
        .init(
            i2c,
            &clock_cfg,
            es8311::Resolution::Bits16,
            es8311::Resolution::Bits16,
            &mut delay,
        )
        .unwrap();
    es8311.volume_set(i2c, 80, None).unwrap();
    es8311.mute(i2c, false).unwrap();
}

async fn handle_i2s_rx(
    mut transaction: I2sRxDmaTransfer<'static, esp_hal::Async, DmaRxStreamBuf>,
) {
    let mut data = [0u8; DMA_CHUNK_BYTES * 8];
    let mut chunk: Vec<u8> = Vec::with_capacity(MIC_CHUNK_BYTES);
    let mut muted_until = Instant::EPOCH;
    let mut hangover = 0u32;
    // I2S EOF is not a multiple of a stereo frame, so a pop can end mid-frame.
    // Dropping those bytes shifts every later sample and turns the mic into noise.
    let mut pending = [0u8; 4];
    let mut pending_len = 0usize;

    loop {
        let count = transaction.pop(&mut data);
        if count == 0 {
            // DescriptorEmpty means the DMA stopped. Unwrapping that killed capture
            // and playback together; restart instead.
            if let Err(err) = transaction.wait_for_available_async().await {
                println!("i2s rx dma stalled: {:?}", err);
                transaction = restart_rx(transaction).await;
            }
            continue;
        }

        let enabled = MIC_ENABLED.load(Ordering::SeqCst);
        if !enabled {
            chunk.clear();
            hangover = 0;
        }

        let now = Instant::now();
        if MODEL_SPEAKING.load(Ordering::SeqCst) {
            muted_until = now + ECHO_TAIL;
        }
        let muted = !enabled || now < muted_until;
        if muted {
            hangover = 0;
        }

        let mut offset = 0;
        if pending_len > 0 {
            while pending_len < 4 && offset < count {
                pending[pending_len] = data[offset];
                pending_len += 1;
                offset += 1;
            }
            if pending_len == 4 {
                if enabled {
                    push_mic_sample(&mut chunk, mic_sample(&pending, muted, &mut hangover));
                }
                pending_len = 0;
            }
        }
        // A short pop may only fill the leftover frame. Don't drop those bytes.
        if pending_len == 0 {
            let aligned = (count - offset) / 4 * 4;
            for frame in data[offset..offset + aligned].chunks_exact(4) {
                if enabled {
                    push_mic_sample(&mut chunk, mic_sample(frame, muted, &mut hangover));
                }
            }
            let tail = &data[offset + aligned..count];
            pending[..tail.len()].copy_from_slice(tail);
            pending_len = tail.len();
        }

        embassy_futures::yield_now().await;
    }
}

fn mic_sample(frame: &[u8], muted: bool, hangover: &mut u32) -> i16 {
    if muted {
        return 0;
    }
    // Left channel is MIC1.
    let sample = i16::from_le_bytes([frame[0], frame[1]]);
    if sample.unsigned_abs() >= NOISE_GATE {
        *hangover = HANGOVER_SAMPLES;
        sample
    } else if *hangover > 0 {
        *hangover -= 1;
        sample
    } else {
        0
    }
}

fn push_mic_sample(chunk: &mut Vec<u8>, sample: i16) {
    chunk.extend_from_slice(&sample.to_le_bytes());
    if chunk.len() >= MIC_CHUNK_BYTES {
        let full = core::mem::replace(chunk, Vec::with_capacity(MIC_CHUNK_BYTES));
        if MIC_CHANNEL.try_send(full).is_err() {
            println!("mic chunk dropped");
        }
    }
}

async fn restart_rx(
    transaction: I2sRxDmaTransfer<'static, esp_hal::Async, DmaRxStreamBuf>,
) -> I2sRxDmaTransfer<'static, esp_hal::Async, DmaRxStreamBuf> {
    let (mut rx, mut buf) = transaction.stop();
    loop {
        match rx.read(buf) {
            Ok(transaction) => return transaction,
            Err((err, rx2, buf2)) => {
                println!("i2s rx restart failed: {:?}", err);
                rx = rx2;
                buf = buf2;
                Timer::after(embassy_time::Duration::from_millis(20)).await;
            }
        }
    }
}

async fn handle_i2s_tx(
    mut transaction: I2sTxDmaTransfer<'static, esp_hal::Async, DmaTxStreamBuf>,
) {
    let mut mono = alloc::vec![0i16; TX_BUF_BYTES / 4];

    loop {
        if transaction.available_bytes() < 4 {
            if let Err(err) = transaction.wait_for_available_async().await {
                println!("i2s tx dma stalled: {:?}", err);
                transaction = restart_tx(transaction).await;
            }
            continue;
        }

        let written = transaction.push_with(|out| {
            let frames = (out.len() / 4).min(mono.len());
            if frames == 0 {
                return 0;
            }
            let (played, remaining) = PLAYBACK.lock(|playback| {
                let mut playback = playback.borrow_mut();
                let played = playback.pop(&mut mono[..frames]);
                (played, playback.len())
            });

            let mut peak = 0u32;
            for (i, frame) in out[..frames * 4].chunks_exact_mut(4).enumerate() {
                let sample = if i < played { mono[i] } else { 0 };
                peak = peak.max(sample.unsigned_abs() as u32);
                let bytes = sample.to_le_bytes();
                frame.copy_from_slice(&[bytes[0], bytes[1], bytes[0], bytes[1]]);
            }

            MODEL_SPEAKING.store(played > 0 || remaining > 0, Ordering::SeqCst);
            SPEECH_LEVEL.store(peak, Ordering::Relaxed);

            frames * 4
        });
        if written == 0 {
            if let Err(err) = transaction.wait_for_available_async().await {
                println!("i2s tx dma stalled: {:?}", err);
                transaction = restart_tx(transaction).await;
            }
        }
    }
}

async fn restart_tx(
    transaction: I2sTxDmaTransfer<'static, esp_hal::Async, DmaTxStreamBuf>,
) -> I2sTxDmaTransfer<'static, esp_hal::Async, DmaTxStreamBuf> {
    let (mut tx, mut buf) = transaction.stop();
    loop {
        match tx.write(buf) {
            Ok(transaction) => return transaction,
            Err((err, tx2, buf2)) => {
                println!("i2s tx restart failed: {:?}", err);
                tx = tx2;
                buf = buf2;
                Timer::after(embassy_time::Duration::from_millis(20)).await;
            }
        }
    }
}
