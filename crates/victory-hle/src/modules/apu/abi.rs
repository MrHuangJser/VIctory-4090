use super::*;

#[test]
fn layouts_match_the_console() {
    assert_layout!(ConnectInput, 24, {
        process: 0, streams: 4, commands_per_stream: 8, memory: 12, frames_per_output: 16, options: 20,
    });
    assert_layout!(ConnectOutput, 16, { memory: 0, result_event: 8 });
    assert_layout!(CommandId, 24, { kind: 0, stream: 4, sequence: 8, options: 12, context: 16 });
    assert_layout!(Activate, 56, {
        id: 0, channels: 24, init_length: 28, init: 32, start_pitch: 40, processing_length: 44,
        processing: 48,
    });
    assert_layout!(Process, 64, {
        id: 0, pitch_ramp: 24, target_pitch: 28, first_frame: 32, frame_count: 36,
        input_length: 40, input: 44, output_length: 52, output: 56,
    });
    assert_layout!(ApuResult, 80, {
        id: 0, state: 24, state_data: 28, usec: 36, error: 44, frames: 48, output_length: 52,
        output: 56, pitch: 64, input_length: 68, input: 72,
    });
}
