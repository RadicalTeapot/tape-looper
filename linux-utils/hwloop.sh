#!/bin/bash
# Overdub check through a cable from Studio 68c output 1 to mic input 1.
# Extra arguments go to loopback-test (for example --save).
DEV=usb-PreSonus_Studio_68c_0141D218-00
(
  for i in $(seq 100); do                     # wait up to 2 s for the node's ports
    pw-link -i | grep -q "^Tape Looper:in_L" && break
    sleep 0.02
  done
  pw-link "Tape Looper:out_L" "alsa_output.$DEV.pro-output-0:playback_AUX0"   # out_L -> output 1
  pw-link "alsa_input.$DEV.pro-input-0:capture_AUX0" "Tape Looper:in_L"       # mic input 1 -> in_L
) &
./target/debug/tape-looper loopback-test "$@"
code=$?
wait
exit $code
