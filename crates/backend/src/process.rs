//! The process callback the app hands a backend, and the planar buffers backends call it with.

/// The most input or output channels one stream can have.
///
/// Backends build the per-block channel lists on the stack, so this bounds them without allocating.
pub const MAX_CHANNELS: usize = 32;

/// The work the app hands a backend: called once per block on the audio thread.
///
/// The backend knows nothing about what happens inside. In the app, this runs `Engine::process`.
///
/// # Real-time rules
///
/// `process` runs on the audio thread. It must not allocate, lock, log, block, or touch files or the
/// network. Debug builds of the app check the no-allocation rule with `assert_no_alloc`.
///
/// Any `FnMut(&[&[f32]], &mut [&mut [f32]]) + Send + 'static` closure implements this trait.
pub trait Process: Send + 'static {
    /// Processes one block.
    ///
    /// - `inputs.len()` and `outputs.len()` are the channel counts asked for in
    ///   [`StreamConfig`](crate::StreamConfig), whatever the devices have. A mono input device feeds
    ///   every input channel; otherwise input channels the device lacks arrive as silence. Output
    ///   channels beyond what the device has are dropped.
    /// - Every slice has the same length: at least 1 frame and at most
    ///   [`StreamInfo::max_block_frames`](crate::StreamInfo::max_block_frames). Block lengths may vary
    ///   from one call to the next.
    /// - Output slices arrive filled with silence.
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]]);
}

impl<F> Process for F
where
    F: FnMut(&[&[f32]], &mut [&mut [f32]]) + Send + 'static,
{
    fn process(&mut self, inputs: &[&[f32]], outputs: &mut [&mut [f32]]) {
        self(inputs, outputs)
    }
}

/// Non-interleaved audio storage owned by a backend: one run of `capacity` frames per channel, allocated
/// once when the stream starts.
pub(crate) struct Planar {
    data: Vec<f32>,
    channels: usize,
    capacity: usize,
}

impl Planar {
    /// Allocates silent storage. Call this before audio starts, never on the audio thread.
    pub(crate) fn new(channels: usize, capacity: usize) -> Self {
        let capacity = capacity.max(1);
        Self {
            data: vec![0.0; channels * capacity],
            channels,
            capacity,
        }
    }

    /// Number of channels.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn channels(&self) -> usize {
        self.channels
    }

    /// Frames each channel can hold.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn capacity(&self) -> usize {
        self.capacity
    }

    /// Silences the first `frames` frames of every channel.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn silence(&mut self, frames: usize) {
        for run in self.data.chunks_exact_mut(self.capacity) {
            run[..frames].fill(0.0);
        }
    }

    /// All samples, channel after channel, each channel `capacity` frames long.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn samples_mut(&mut self) -> &mut [f32] {
        &mut self.data
    }

    /// One channel's whole run of `capacity` frames.
    #[cfg_attr(not(windows), allow(dead_code))]
    pub(crate) fn channel(&self, channel: usize) -> &[f32] {
        &self.data[channel * self.capacity..(channel + 1) * self.capacity]
    }
}

/// Calls `process` with the first `frames` frames of each buffer. Zeroes the outputs first. Does not
/// allocate.
pub(crate) fn call_process(
    process: &mut dyn Process,
    input: &Planar,
    output: &mut Planar,
    frames: usize,
) {
    debug_assert!(frames >= 1 && frames <= input.capacity && frames <= output.capacity);
    debug_assert!(input.channels <= MAX_CHANNELS && output.channels <= MAX_CHANNELS);

    let mut in_runs = input.data.chunks_exact(input.capacity);
    let inputs: [&[f32]; MAX_CHANNELS] =
        std::array::from_fn(|_| in_runs.next().map_or(&[][..], |run| &run[..frames]));

    let mut out_runs = output.data.chunks_exact_mut(output.capacity);
    let mut outputs: [&mut [f32]; MAX_CHANNELS] = std::array::from_fn(|_| match out_runs.next() {
        Some(run) => {
            let block = run.split_at_mut(frames).0;
            block.fill(0.0);
            block
        }
        None => Default::default(),
    });

    process.process(&inputs[..input.channels], &mut outputs[..output.channels]);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// What one process call saw: channel counts, each input channel, and whether outputs were silent.
    type Seen = (usize, usize, Vec<Vec<f32>>, bool);

    fn recorder() -> (Arc<Mutex<Option<Seen>>>, impl Process) {
        let seen = Arc::new(Mutex::new(None));
        let sink = Arc::clone(&seen);
        let process = move |ins: &[&[f32]], outs: &mut [&mut [f32]]| {
            let silent = outs.iter().all(|ch| ch.iter().all(|&s| s == 0.0));
            *sink.lock().unwrap() = Some((
                ins.len(),
                outs.len(),
                ins.iter().map(|ch| ch.to_vec()).collect(),
                silent,
            ));
            if let Some(last) = outs.last_mut() {
                last.fill(0.5);
            }
        };
        (seen, process)
    }

    #[test]
    fn call_process_passes_each_channel_and_zeroes_outputs() {
        let mut input = Planar::new(2, 8);
        input.data[..8].fill(1.0); // channel 0
        input.data[8..].fill(2.0); // channel 1
        let mut output = Planar::new(3, 8);
        output.data.fill(9.0);

        let (seen, mut process) = recorder();
        call_process(&mut process, &input, &mut output, 5);

        let (n_in, n_out, ins, outputs_silent) = seen.lock().unwrap().take().expect("called");
        assert_eq!((n_in, n_out), (2, 3));
        assert_eq!(ins, vec![vec![1.0; 5], vec![2.0; 5]]);
        assert!(outputs_silent, "outputs must arrive zeroed");
        // The callback wrote 0.5 into the first 5 frames of channel 2; the rest is untouched.
        assert_eq!(&output.data[16..21], &[0.5; 5]);
        assert_eq!(&output.data[21..24], &[9.0; 3]);
    }

    #[test]
    fn call_process_handles_no_inputs() {
        let input = Planar::new(0, 4);
        let mut output = Planar::new(2, 4);
        let (seen, mut process) = recorder();
        call_process(&mut process, &input, &mut output, 4);
        let (n_in, n_out, _, _) = seen.lock().unwrap().take().expect("called");
        assert_eq!((n_in, n_out), (0, 2));
    }
}
