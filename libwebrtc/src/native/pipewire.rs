// Copyright 2026 LiveKit, Inc.
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! PipeWire beside libwebrtc on Linux.

/// Loads `libpipewire-0.3.so.0` for the PipeWire functions libwebrtc links.
///
/// libwebrtc defines its own forwarding copies of PipeWire's functions, which
/// code linked into the same binary calls in place of the library's, and which
/// stay unset until PipeWire is loaded. A binary that uses PipeWire through
/// another crate calls this before its first PipeWire call. Loading happens
/// once; later calls return the first result.
///
/// Returns whether PipeWire was loaded.
pub fn initialize() -> bool {
    webrtc_sys::pipewire::ffi::InitializePipeWire()
}
