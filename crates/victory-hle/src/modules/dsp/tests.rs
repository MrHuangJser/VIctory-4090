use super::*;

#[test]
fn convolution_stream_as_the_title_drives_it() {
    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(
        XDspConnectWithMaximumStreamLimit(
            base.as_mut_ptr().cast(),
            0x10_0000,
            24,
            0x80,
            1,
            &mut dsp
        ),
        S_OK
    );
    let ir = vec![0f32; 0x800];
    // Stereo convolution with option 2, as the title asks for.
    let desc = StreamDesc {
        kind: CONVOLUTION,
        options: 2,
        frames: 0x400,
        channels: 2,
        ir_floats: 0x800,
        ir: ir.as_ptr(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let mut output = vec![1f32; 0x800];
    let input = vec![0.5f32; 0x800];
    let command = Command {
        gains: [1.0, 1.0],
        input: input.as_ptr(),
        output: output.as_mut_ptr(),
        reserved: 0,
    };
    let mut ticket = 0;
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    // SAFETY: the stream's status block.
    let (completed, result) = unsafe { ((*status).completed, (*status).result) };
    assert_eq!((completed, result), (ticket, S_OK));
    assert!(output.iter().all(|&s| s == 0.0));
    assert_eq!(XDspDeactivate(stream), S_OK);

    // Mono streams refuse stereo options; transforms are mono only.
    let bad = StreamDesc {
        channels: 1,
        ..desc
    };
    assert_eq!(
        XDspActivate(dsp, &bad, &mut status, &mut stream),
        E_INVALIDARG
    );
    let transform = StreamDesc {
        kind: 2,
        options: 0,
        channels: 1,
        ir_floats: 0,
        ir: std::ptr::null(),
        ..desc
    };
    assert_eq!(
        XDspActivate(dsp, &transform, &mut status, &mut stream),
        S_OK
    );
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}

#[test]
fn a_mono_convolution_is_computed() {
    let mut base = vec![0u8; 0x10_0000];
    let mut dsp = std::ptr::null_mut();
    assert_eq!(XDspConnectWithMaximumStreamLimit(base.as_mut_ptr().cast(), 0x10_0000, 24, 0x80, 1, &mut dsp), S_OK);
    // a response of one sample, 0.5, two samples late
    let ir = convolve::layout(&[0.0, 0.0, 0.5]);
    let desc = StreamDesc {
        kind: CONVOLUTION,
        options: 0,
        frames: 0x400,
        channels: 1,
        ir_floats: ir.len() as u32,
        ir: ir.as_ptr(),
    };
    let (mut status, mut stream) = (std::ptr::null(), std::ptr::null_mut());
    assert_eq!(XDspActivate(dsp, &desc, &mut status, &mut stream), S_OK);
    let input: Vec<f32> = (0..0x400).map(|i| (i % 7) as f32 / 7.0).collect();
    let mut output = vec![0f32; 0x400];
    let command = Command { gains: [1.0, 1.0], input: input.as_ptr(), output: output.as_mut_ptr(), reserved: 0 };
    let mut ticket = 0;
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    for n in 2..0x400 {
        let want = input[n - 2] * 0.5 * gain();
        assert!((output[n] - want).abs() < 1e-4, "sample {n}: {} vs {want}", output[n]);
    }
    // A scale from 1.0 down to 0.0 across the next block.
    let command = Command { gains: [1.0, 0.0], ..command };
    assert_eq!(XDspSubmitCommand(stream, &command, &mut ticket), S_OK);
    for n in 0..0x400 {
        let earlier = if n < 2 { input[0x400 - 2 + n] } else { input[n - 2] };
        let want = earlier * 0.5 * gain() * (1.0 - n as f32 / 0x400 as f32);
        // The FFT leaves noise of about 1e-4 across the block boundary.
        assert!((output[n] - want).abs() < 1e-3, "sample {n}: {} vs {want}", output[n]);
    }
    assert_eq!(XDspDeactivate(stream), S_OK);
    assert_eq!(XDspDisconnect(dsp), S_OK);
}
