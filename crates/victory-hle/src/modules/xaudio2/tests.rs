use super::*;
use crate::modules::xgameruntime::S_OK;

#[test]
fn layouts_match_the_headers() {
    assert_eq!(size_of::<WaveFormat>(), 18);
    assert_eq!(size_of::<Xma2Format>(), 18 + 34);
    assert_eq!(std::mem::offset_of!(Xma2Format, samples_encoded), 24);
    assert_eq!(std::mem::offset_of!(Xma2Format, blocks), 50);
    assert_eq!(size_of::<Buffer>(), 44);
    assert_eq!(std::mem::offset_of!(Buffer, play_begin), 16);
    assert_eq!(std::mem::offset_of!(Buffer, context), 36);
    assert_eq!(size_of::<VoiceState>(), 20);
    assert_eq!(std::mem::offset_of!(VoiceState, samples_played), 12);
}

#[test]
fn streams_carry_one_or_two_channels() {
    assert_eq!(streams(1, 1), Some(vec![1]));
    assert_eq!(streams(2, 1), Some(vec![2]));
    assert_eq!(streams(6, 3), Some(vec![2, 2, 2]));
    assert_eq!(streams(5, 3), Some(vec![2, 2, 1]));
    assert_eq!(streams(2, 2), Some(vec![1, 1]));
    for (c, s) in [(3, 1), (0, 1), (1, 2), (2, 0)] {
        assert_eq!(streams(c, s), None, "{c} channels, {s} streams");
    }
}

fn buffer(play: (u32, u32), looped: (u32, u32, u32)) -> Buffer {
    Buffer {
        flags: 0x40,
        bytes: 0,
        data: std::ptr::null(),
        play_begin: play.0,
        play_length: play.1,
        loop_begin: looped.0,
        loop_length: looped.1,
        loop_count: looped.2,
        context: 0x1234 as Ptr,
    }
}

#[test]
fn play_and_loop_regions_fit_the_decoded_samples() {
    let r = |b: Buffer| (b.play_begin, b.play_length, b.loop_begin, b.loop_length, b.loop_count);
    // Fits: kept as asked, with the flags and context.
    let b = fit(&buffer((128, 512), (256, 128, 255)), 1024);
    assert_eq!(r(b), (128, 512, 256, 128, 255));
    assert_eq!((b.flags, b.context as usize), (0x40, 0x1234));
    // A play region past the samples plays all of them; a loop past the
    // play region does not loop.
    assert_eq!(r(fit(&buffer((900, 512), (0, 0, 0)), 1024)), (0, 0, 0, 0, 0));
    assert_eq!(r(fit(&buffer((0, 0), (1000, 100, 2)), 1024)), (0, 0, 0, 0, 0));
    // No loop count: no loop region either.
    assert_eq!(r(fit(&buffer((0, 0), (10, 10, 0)), 1024)), (0, 0, 0, 0, 0));
    // A loop to the end of the play region.
    assert_eq!(r(fit(&buffer((0, 0), (512, 0, 1)), 1024)), (0, 0, 512, 0, 1));
}

fn xma2(channels: u16, streams: u16) -> Xma2Format {
    Xma2Format {
        wfx: WaveFormat {
            tag: WAVE_FORMAT_XMA2,
            channels,
            rate: 48_000,
            bytes_per_second: 0,
            block_align: channels * 2,
            bits: 16,
            extra: 34,
        },
        streams,
        channel_mask: 3,
        samples_encoded: 512,
        bytes_per_block: 2048,
        play_begin: 0,
        play_length: 0,
        loop_begin: 0,
        loop_length: 0,
        loop_count: 0,
        encoder_version: 4,
        blocks: 1,
    }
}

/// The host's XAudio2 refuses an XMA2 voice; ours makes one, takes a
/// buffer for it and destroys it. Skipped without an audio device.
#[test]
fn xma2_voices_play_through_the_host() {
    let mut engine = std::ptr::null_mut();
    assert_eq!(XAudio2Create(&mut engine, 0x0400, 1), S_OK);
    type CreateMastering = extern "system" fn(Ptr, *mut Ptr, u32, u32, u32, *const u16, Ptr, u32) -> HRESULT;
    // SAFETY: slot 7 of our engine is `CreateMasteringVoice`.
    let mastering_fn: CreateMastering = unsafe { std::mem::transmute(*table(engine).add(CREATE_MASTERING_VOICE)) };
    let mut mastering = std::ptr::null_mut();
    // The console's flag for game DVR, which the host would not know.
    let hr = mastering_fn(engine, &mut mastering, 0, 0, 0x4000, std::ptr::null(), std::ptr::null_mut(), 6);
    // CO_E_NOTINITIALIZED: COM was not kept for the title (`keep_com`).
    assert_ne!(hr, 0x8004_01F0_u32 as i32, "the mastering voice needs COM");
    if hr < 0 {
        eprintln!("skipping: no audio device for a mastering voice ({hr:#x})");
        release(engine);
        return;
    }
    type CreateSource = extern "system" fn(Ptr, *mut Ptr, *const WaveFormat, u32, f32, Ptr, Ptr, Ptr) -> HRESULT;
    let format = xma2(2, 1);
    let null = std::ptr::null_mut();
    // SAFETY: the host's own `CreateSourceVoice`, behind ours.
    let host: CreateSource = unsafe { original(engine, ENGINE_METHODS, CREATE_SOURCE_VOICE) };
    let mut voice = null;
    assert!(host(engine, &mut voice, (&raw const format).cast(), 0, 2.0, null, null, null) < 0, "the host takes XMA2");
    // SAFETY: slot 5 of our engine is ours.
    let ours: CreateSource = unsafe { std::mem::transmute(*table(engine).add(CREATE_SOURCE_VOICE)) };
    let hr = ours(engine, &mut voice, (&raw const format).cast(), 0x0400, 2.0, null, null, null);
    assert_eq!(hr, S_OK, "{hr:#x}");
    assert!(super::voice(voice).is_some());

    // A packet in which no frame begins: nothing decodes, and a moment
    // of silence is queued in its place.
    let packet = [0u8; xma::PACKET_BYTES];
    let b = Buffer { bytes: packet.len() as u32, data: packet.as_ptr(), ..buffer((0, 0), (0, 0, 0)) };
    type Submit = extern "system" fn(Ptr, *const Buffer, Ptr) -> HRESULT;
    // SAFETY: slot 21 of the voice is ours.
    let submit: Submit = unsafe { std::mem::transmute(*table(voice).add(SUBMIT_SOURCE_BUFFER)) };
    assert_eq!(submit(voice, &b, null), S_OK);
    // SAFETY: slot 25 is the host's `GetState`.
    let get_state: extern "system" fn(Ptr, *mut VoiceState, u32) = unsafe { std::mem::transmute(*table(voice).add(GET_STATE)) };
    let mut state = VoiceState { context: null, queued: 0, samples_played: 0 };
    get_state(voice, &mut state, NO_SAMPLES_PLAYED);
    assert_eq!((state.queued, state.context as usize), (1, 0x1234));

    // SAFETY: slot 18 of the voice is ours, then the mastering voice's own.
    let destroy: extern "system" fn(Ptr) = unsafe { std::mem::transmute(*table(voice).add(DESTROY_VOICE)) };
    destroy(voice);
    assert!(super::voice(voice).is_none());
    // SAFETY: as above.
    let destroy: extern "system" fn(Ptr) = unsafe { std::mem::transmute(*table(mastering).add(DESTROY_VOICE)) };
    destroy(mastering);
    release(engine);
}

fn release(object: Ptr) {
    // SAFETY: slot 2 is `Release`.
    let release: extern "system" fn(Ptr) -> u32 = unsafe { std::mem::transmute(*table(object).add(2)) };
    release(object);
}
