# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [0.1.8](https://github.com/Remade-With-Rust/rusty_esp_video/compare/rusty_esp_video-core-v0.1.7...rusty_esp_video-core-v0.1.8) - 2026-12-31

### Fixed

- mjpeg_reader moved half a part when the buffer was small
- mpegts clock stood at zero after the time stamp wrapped
- udp took a repeated fragment for a missing one
- rtp panicked on a JPEG whose only table has identifier 1
- mjpeg_reader lost timestamps after 71.6 minutes on 32 bits
- mjpeg_reader panicked on a huge Content-Length
- mjpeg_reader refused every quoted boundary

### Other

- pie-s3 builds for the ESP32-S3
- rusty_h264 1.0, rusty_jpeg 0.5.3 and the newest siblings
- a fragment in order is taken without the search
- a request's target is cut at its question mark once
- page firmware: a picture goes to the socket from where it lies
- four digits a step above 32 bits, without the library
- rtp, pacer: a time is scaled without the 64-bit division
- a delimiter is compared, its end is not searched for
- the blank line is looked for four bytes a step
- rtp, udp: header fields are stored, not copied
- released bytes are left behind, not moved over
- a header name is refused at its last byte
- the parsed part is kept, not only its length
- the blank line is looked for four bytes a step
- the Huffman tables are compared eight bytes a step
- http, mjpeg_http: digits are sent as the bytes they are
- a matching Huffman table is not counted
- a response leaves in one write
- a /stream part leaves in three writes, not nine
- a part's headers are not parsed again at every chunk
- find looks for the first byte, then compares
- the three kinds of packet are cut apart
- starts_with_aud reads the first unit's first byte
- one walk of the access unit instead of two
- the start-code scan steps over bytes that rule codes out
- FU-A fragments keep the header they share
- a packet's datagram header is written once
- a JPEG frame's packet headers are written once
- rtp, pacer: 64-bit time scaling, 128 bits only on overflow
- digits from 32-bit arithmetic, nine at a time

## [0.1.7](https://github.com/Remade-With-Rust/rusty_esp_video/compare/rusty_esp_video-core-v0.1.6...rusty_esp_video-core-v0.1.7) - 2026-11-29

### Other

- bump rusty_jpeg to 0.5.2 ([#11](https://github.com/Remade-With-Rust/rusty_esp_video/pull/11))
- rusty_h264 0.16 -> 0.17.4

## [0.1.5](https://github.com/Remade-With-Rust/rusty_esp_video/compare/rusty_esp_video-core-v0.1.4...rusty_esp_video-core-v0.1.5) - 2026-10-18

### Other

- house dependencies to current (wave 7) ([#4](https://github.com/Remade-With-Rust/rusty_esp_video/pull/4))
