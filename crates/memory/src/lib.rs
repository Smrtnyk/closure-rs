/*
 * Copyright 2026 The closure-rs Authors.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

//! Not in Java: the C library functions that copy, fill and compare memory (`memcpy`, `memmove`,
//! `memset`, `memcmp`, `bcmp`) for the released Linux x64 binary.
//!
//! That binary is linked with musl, whose versions for x86-64 are small instead of fast: `rep movsq`
//! for every copy, with a start-up cost of tens of cycles, and a comparison byte by byte. Most
//! calls are for less than 64 bytes. They took 6% of the compiler's time, and half as much with
//! those of glibc. The ones in `memory.c` are as fast as glibc's here: a benchmark job takes 4 to 7%
//! less time with them, and its output is the same.
//!
//! `build.rs` compiles them for that target only. The linker takes the first definition that it
//! finds, and this crate comes before the C library. Every other target uses the functions of its
//! system. The crate has nothing for Rust code to call: a program links it with
//! `use closure_memory as _;`.
