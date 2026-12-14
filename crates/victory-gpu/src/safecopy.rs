//! Copies between our memory and the title's that fail instead of faulting.
//!
//! Title memory may be unmapped, remapped or made read-only by the title's
//! other threads while we copy it, so copies went through the kernel
//! (`ReadProcessMemory`, `NtWriteVirtualMemory`), which reports a missing
//! page instead of faulting: some 35,000 calls a frame, each of which locks
//! the pages it copies, 39 ms of kernel time on the submitting thread alone.
//!
//! [`copy`] is one `rep movsb` (SSE2 moves under [`small_copy`]'s limit). A fault in it is taken by the handler of
//! [`crate::watch`] (`on_write`, the first in the process), which opens a
//! block we guard ourselves and lets the copy go on, and otherwise sends it
//! to its failing exit. `VICTORY_SAFE_COPY=0`: through the kernel, as before.

use std::sync::OnceLock;

std::arch::global_asm!(
    ".globl victory_safe_copy",
    ".globl victory_safe_copy_at",
    ".globl victory_safe_copy_after",
    ".globl victory_safe_copy_failed",
    // rcx destination, rdx source, r8 bytes, r9 the small-copy limit
    // ([`small_copy`]); eax: whether all were copied.
    // A leaf that leaves the stack alone (the two registers it must give
    // back are kept in volatile ones), so a stack walk through it works.
    "victory_safe_copy:",
    "mov r10, rsi",
    "mov r11, rdi",
    "mov rdi, rcx",
    "mov rsi, rdx",
    "mov rcx, r8",
    "victory_safe_copy_at:",
    // Under 1 KiB (`VICTORY_SMALL_COPY`, on by default): 16-byte SSE2 moves,
    // then 8-byte ones and single bytes, all inside the fault range, so a
    // fault leaves through the failing exit as one in `rep movsb` does.
    // `rep movsb` starts slowly on Zen 2: 256-byte pieces went 3.9-6.0 GB/s
    // against memcpy's 15-16 GB/s (copy_costs on a Ryzen 7 3700X); from
    // 4 KiB it is as fast as anything (memory bound).
    "cmp rcx, r9",
    "jae 17f",
    "cmp rcx, 32",
    "jb 13f",
    "12:",
    "movdqu xmm0, xmmword ptr [rsi]",
    "movdqu xmm1, xmmword ptr [rsi + 16]",
    "movdqu xmmword ptr [rdi], xmm0",
    "movdqu xmmword ptr [rdi + 16], xmm1",
    "add rsi, 32",
    "add rdi, 32",
    "sub rcx, 32",
    "cmp rcx, 32",
    "jae 12b",
    "13:",
    "cmp rcx, 8",
    "jb 15f",
    "14:",
    "mov rax, qword ptr [rsi]",
    "mov qword ptr [rdi], rax",
    "add rsi, 8",
    "add rdi, 8",
    "sub rcx, 8",
    "cmp rcx, 8",
    "jae 14b",
    "15:",
    "test rcx, rcx",
    "jz victory_safe_copy_after",
    "16:",
    "mov al, byte ptr [rsi]",
    "mov byte ptr [rdi], al",
    "inc rsi",
    "inc rdi",
    "dec rcx",
    "jnz 16b",
    "jmp victory_safe_copy_after",
    "17:",
    "rep movsb",
    "victory_safe_copy_after:",
    "mov eax, 1",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    "victory_safe_copy_failed:",
    "xor eax, eax",
    "mov rsi, r10",
    "mov rdi, r11",
    "ret",
    ".globl victory_safe_put",
    ".globl victory_safe_put_at",
    ".globl victory_safe_put_after",
    ".globl victory_safe_put_failed",
    // rcx destination, rdx what was there, r8 what is to be there, r9 blocks
    // of eight dwords: stores the dwords in which the two differ, and no
    // other byte. eax: whether all could be stored.
    "victory_safe_put:",
    "test r9, r9",
    "jz 4f",
    "vpcmpeqd ymm3, ymm3, ymm3",
    "2:",
    "vmovdqu ymm1, ymmword ptr [r8]",
    "vpcmpeqd ymm2, ymm1, ymmword ptr [rdx]",
    "vmovmskps eax, ymm2",
    "cmp eax, 255",
    "je 3f",
    "vpxor ymm2, ymm2, ymm3",
    "victory_safe_put_at:",
    "vpmaskmovd ymmword ptr [rcx], ymm2, ymm1",
    "victory_safe_put_after:",
    "nop",
    "3:",
    "add rcx, 32",
    "add rdx, 32",
    "add r8, 32",
    "dec r9",
    "jnz 2b",
    "vzeroupper",
    "4:",
    "mov eax, 1",
    "ret",
    "victory_safe_put_failed:",
    "vzeroupper",
    "xor eax, eax",
    "ret",
    ".globl victory_safe_merge",
    ".globl victory_safe_merge_at",
    ".globl victory_safe_merge_after",
    ".globl victory_safe_merge_failed",
    // rcx title memory, rdx what the card holds, r8 what it held when last
    // looked at, r9 blocks of 32 bytes, fifth where the two counts go. Where
    // a byte of the second differs from the third, it goes into title memory
    // (as whole dwords, and only dwords that then differ from what is there)
    // and into the third; each block of title memory is read just before it
    // is written. rax: the blocks left when a page of title memory could not
    // be read or written (0: all done). The counts: blocks in which the
    // second and third differed, dwords stored in title memory.
    "victory_safe_merge:",
    "xor r10d, r10d",
    "xor r11d, r11d",
    "test r9, r9",
    "jz 6f",
    // 128-byte (4x32B) AVX2 fast-skip for identical stretches (~78% of landed blocks).
    // Uses only Windows x64 volatile ymm0..ymm5 with zero stack touches.
    "1:",
    "cmp r9, 4",
    "jb 2f",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymm1, ymmword ptr [rdx + 32]",
    "vmovdqu ymm2, ymmword ptr [rdx + 64]",
    "vmovdqu ymm3, ymmword ptr [rdx + 96]",
    "vpxor ymm4, ymm0, ymmword ptr [r8]",
    "vpxor ymm5, ymm1, ymmword ptr [r8 + 32]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm2, ymmword ptr [r8 + 64]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm3, ymmword ptr [r8 + 96]",
    "vpor ymm4, ymm4, ymm5",
    "vptest ymm4, ymm4",
    "jnz 2f",
    "add rcx, 128",
    "add rdx, 128",
    "add r8, 128",
    "sub r9, 4",
    "jnz 1b",
    "jmp 6f",
    "2:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vpcmpeqb ymm1, ymm0, ymmword ptr [r8]",
    "vpmovmskb eax, ymm1",
    "cmp eax, -1",
    "je 5f",
    // Only use whole-dword `vpmaskmovd`/`vmovdqu` when every 4-byte lane in
    // `ymm1` is either 100% unchanged (`0xFFFFFFFF`) or 100% GPU-changed
    // (`0x00000000`). Partial-dword changes (1..3 bytes in a dword) jump to
    // the byte-granular path `8:` so we NEVER read-modify-write untouched
    // sibling bytes (preventing lost updates on concurrent CPU `u16`/`u8` writes).
    "vpcmpeqd ymm5, ymm5, ymm5",
    "vpcmpeqd ymm4, ymm1, ymm5",
    "vpxor ymm2, ymm2, ymm2",
    "vpcmpeqd ymm2, ymm1, ymm2",
    "vpor ymm3, ymm4, ymm2",
    "vpmovmskb eax, ymm3",
    "cmp eax, -1",
    "jne 8f",
    "victory_safe_merge_at:",
    "vmovdqu ymm3, ymmword ptr [rcx]",
    "vpcmpeqd ymm4, ymm0, ymm3",
    "vpandn ymm4, ymm4, ymm2",
    "vmovmskps eax, ymm4",
    "test eax, eax",
    "jz 4f",
    "cmp eax, 255",
    "je 3f",
    "vpmaskmovd ymmword ptr [rcx], ymm4, ymm0",
    "jmp 7f",
    "3:",
    "vmovdqu ymmword ptr [rcx], ymm0",
    "jmp 7f",
    // Partial-dword byte-granular path: stays inside
    // `victory_safe_merge_at..victory_safe_merge_after` with `r9`/`r10`/`r11`
    // and `rsp` intact so any VEH fault routes cleanly to
    // `victory_safe_merge_failed`.
    "8:",
    "vmovq xmm2, r8",
    "vmovq xmm3, rdx",
    "vmovq xmm4, rcx",
    "vpmovmskb r8d, ymm1",
    "not r8d",
    "81:",
    "bsf eax, r8d",
    "btr r8d, eax",
    "add rcx, rax",
    "add rdx, rax",
    "mov al, byte ptr [rdx]",
    "cmp byte ptr [rcx], al",
    "je 82f",
    "mov byte ptr [rcx], al",
    "inc r11",
    "82:",
    "vmovq rcx, xmm4",
    "vmovq rdx, xmm3",
    "test r8d, r8d",
    "jnz 81b",
    "vmovq r8, xmm2",
    "jmp 4f",
    "victory_safe_merge_after:",
    "7:",
    "popcnt eax, eax",
    "shl eax, 2",
    "add r11, rax",
    "4:",
    "inc r10",
    "vmovdqu ymmword ptr [r8], ymm0",
    "5:",
    "add rcx, 32",
    "add rdx, 32",
    "add r8, 32",
    "dec r9",
    "jz 6f",
    "test r9, 3",
    "jnz 2b",
    "jmp 1b",
    "6:",
    "victory_safe_merge_failed:",
    "vzeroupper",
    "mov rax, qword ptr [rsp + 40]",
    "mov qword ptr [rax], r10",
    "mov qword ptr [rax + 8], r11",
    "mov rax, r9",
    "ret",
    ".globl victory_safe_changed",
    ".globl victory_safe_changed_at",
    ".globl victory_safe_changed_after",
    ".globl victory_safe_changed_failed",
    // rcx title memory, rdx what was last seen there, r8 records of 32
    // bytes, r9 a bit per record (zeroed by the caller): each record of
    // title memory is read once; where it differs from the one last seen it
    // goes over that one, and then its bit is set. eax: whether all could
    // be read (where one could not, those before it are done).
    "victory_safe_changed:",
    "xor r10d, r10d",
    "test r8, r8",
    "jz 4f",
    "1:",
    "mov rax, r8",
    "sub rax, r10",
    "cmp rax, 4",
    "jb 2f",
    "test cl, 127",
    "jnz 2f",
    // W5-B1: 4x32B (128B-aligned) AVX2 fast-skip: since 128 | 4096, all 4
    // loads lie in the same 4 KiB page. Strictly ONLY `[rcx]` title-memory
    // loads live inside `at..after` (every `[rdx]` load/store sits outside so
    // a destination fault is never misclassified as a source fault).
    "victory_safe_changed_at:",
    "vmovdqu ymm0, ymmword ptr [rcx]",
    "vmovdqu ymm1, ymmword ptr [rcx + 32]",
    "vmovdqu ymm2, ymmword ptr [rcx + 64]",
    "vmovdqu ymm3, ymmword ptr [rcx + 96]",
    "jmp 5f",
    "2:",
    "vmovdqu ymm0, ymmword ptr [rcx]",
    "victory_safe_changed_after:",
    "vpcmpeqb ymm1, ymm0, ymmword ptr [rdx]",
    "vpmovmskb eax, ymm1",
    "cmp eax, -1",
    "je 3f",
    "vmovdqu ymmword ptr [rdx], ymm0",
    "bts qword ptr [r9], r10",
    "3:",
    "add rcx, 32",
    "add rdx, 32",
    "inc r10",
    "cmp r10, r8",
    "jb 1b",
    "jmp 4f",
    // 4x32B `[rdx]` compare strictly outside `at..after` (volatile `ymm0..ymm5`).
    "5:",
    "vpxor ymm4, ymm0, ymmword ptr [rdx]",
    "vpxor ymm5, ymm1, ymmword ptr [rdx + 32]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm2, ymmword ptr [rdx + 64]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm3, ymmword ptr [rdx + 96]",
    "vpor ymm4, ymm4, ymm5",
    "vptest ymm4, ymm4",
    "jz 9f",
    // Slow path for 4x32B group when >= 1 record differed: commits from
    // already-loaded `ymm0..ymm3` without ever re-reading `[rcx]`.
    "vpcmpeqb ymm4, ymm0, ymmword ptr [rdx]",
    "vpmovmskb eax, ymm4",
    "cmp eax, -1",
    "je 6f",
    "vmovdqu ymmword ptr [rdx], ymm0",
    "bts qword ptr [r9], r10",
    "6:",
    "vpcmpeqb ymm4, ymm1, ymmword ptr [rdx + 32]",
    "vpmovmskb eax, ymm4",
    "cmp eax, -1",
    "je 7f",
    "vmovdqu ymmword ptr [rdx + 32], ymm1",
    "lea r11, [r10 + 1]",
    "bts qword ptr [r9], r11",
    "7:",
    "vpcmpeqb ymm4, ymm2, ymmword ptr [rdx + 64]",
    "vpmovmskb eax, ymm4",
    "cmp eax, -1",
    "je 8f",
    "vmovdqu ymmword ptr [rdx + 64], ymm2",
    "lea r11, [r10 + 2]",
    "bts qword ptr [r9], r11",
    "8:",
    "vpcmpeqb ymm4, ymm3, ymmword ptr [rdx + 96]",
    "vpmovmskb eax, ymm4",
    "cmp eax, -1",
    "je 9f",
    "vmovdqu ymmword ptr [rdx + 96], ymm3",
    "lea r11, [r10 + 3]",
    "bts qword ptr [r9], r11",
    "9:",
    "add rcx, 128",
    "add rdx, 128",
    "add r10, 4",
    "cmp r10, r8",
    "jb 1b",
    "4:",
    "vzeroupper",
    "mov eax, 1",
    "ret",
    "victory_safe_changed_failed:",
    "vzeroupper",
    "xor eax, eax",
    "ret",
    ".globl victory_safe_page_diff_copy",
    ".globl victory_safe_diff_copy_at",
    ".globl victory_safe_diff_copy_after",
    ".globl victory_safe_diff_copy_failed",
    // rcx title memory, rdx what was last seen there, r8 blocks of 128 bytes.
    // Compares 4x32B per iteration without per-block `bts` bitmask writes; on
    // the first differing 128B block, writes those already-loaded 128B registers
    // and streams the remaining 128B blocks without comparing. Every byte of
    // title memory is read at most once.
    // eax: 0 = fault before any diff, 1 = fault after diff written,
    //      2 = ok & identical, 3 = ok & differed (copied into seen).
    "victory_safe_page_diff_copy:",
    "xor r9d, r9d",
    "test r8, r8",
    "jz 5f",
    "victory_safe_diff_copy_at:",
    "2:",
    "vmovdqu ymm0, ymmword ptr [rcx]",
    "vmovdqu ymm1, ymmword ptr [rcx + 32]",
    "vmovdqu ymm2, ymmword ptr [rcx + 64]",
    "vmovdqu ymm3, ymmword ptr [rcx + 96]",
    "vpxor ymm4, ymm0, ymmword ptr [rdx]",
    "vpxor ymm5, ymm1, ymmword ptr [rdx + 32]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm2, ymmword ptr [rdx + 64]",
    "vpor ymm4, ymm4, ymm5",
    "vpxor ymm5, ymm3, ymmword ptr [rdx + 96]",
    "vpor ymm4, ymm4, ymm5",
    "vptest ymm4, ymm4",
    "jnz 3f",
    "add rcx, 128",
    "add rdx, 128",
    "dec r8",
    "jnz 2b",
    "5:",
    "vzeroupper",
    "mov eax, 2",
    "ret",
    "3:",
    "mov r9d, 1",
    "vmovdqu ymmword ptr [rdx], ymm0",
    "vmovdqu ymmword ptr [rdx + 32], ymm1",
    "vmovdqu ymmword ptr [rdx + 64], ymm2",
    "vmovdqu ymmword ptr [rdx + 96], ymm3",
    "add rcx, 128",
    "add rdx, 128",
    "dec r8",
    "jz 6f",
    "4:",
    "vmovdqu ymm0, ymmword ptr [rcx]",
    "vmovdqu ymm1, ymmword ptr [rcx + 32]",
    "vmovdqu ymm2, ymmword ptr [rcx + 64]",
    "vmovdqu ymm3, ymmword ptr [rcx + 96]",
    "vmovdqu ymmword ptr [rdx], ymm0",
    "vmovdqu ymmword ptr [rdx + 32], ymm1",
    "vmovdqu ymmword ptr [rdx + 64], ymm2",
    "vmovdqu ymmword ptr [rdx + 96], ymm3",
    "add rcx, 128",
    "add rdx, 128",
    "dec r8",
    "jnz 4b",
    "6:",
    "victory_safe_diff_copy_after:",
    "vzeroupper",
    "mov eax, 3",
    "ret",
    "victory_safe_diff_copy_failed:",
    "vzeroupper",
    "mov eax, r9d",
    "ret",
    ".globl victory_safe_copy_wc",
    ".globl victory_safe_copy_wc_at",
    ".globl victory_safe_copy_wc_after",
    ".globl victory_safe_copy_wc_failed",
    // rcx destination (write-combined BAR), rdx source (title memory), r8 bytes;
    // eax: whether all were copied. Uses only Windows x64 volatile registers
    // (rcx, rdx, r8, r9, rax, ymm0..3) and 32B-aligned non-temporal streaming
    // stores (`vmovntdq`) + `sfence` to avoid `rep movsb` slowdowns on PCIe WC BAR.
    "victory_safe_copy_wc:",
    "cmp r8, 256",
    "jae victory_safe_copy_wc_at",
    "mov r9d, 1024",
    "jmp victory_safe_copy",
    "victory_safe_copy_wc_at:",
    "mov r9, rcx",
    "neg r9",
    "and r9, 31",
    "jz 21f",
    "sub r8, r9",
    "20:",
    "mov al, byte ptr [rdx]",
    "mov byte ptr [rcx], al",
    "inc rdx",
    "inc rcx",
    "dec r9",
    "jnz 20b",
    "21:",
    "cmp r8, 128",
    "jb 23f",
    "22:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymm1, ymmword ptr [rdx + 32]",
    "vmovdqu ymm2, ymmword ptr [rdx + 64]",
    "vmovdqu ymm3, ymmword ptr [rdx + 96]",
    "vmovntdq ymmword ptr [rcx], ymm0",
    "vmovntdq ymmword ptr [rcx + 32], ymm1",
    "vmovntdq ymmword ptr [rcx + 64], ymm2",
    "vmovntdq ymmword ptr [rcx + 96], ymm3",
    "add rdx, 128",
    "add rcx, 128",
    "sub r8, 128",
    "cmp r8, 128",
    "jae 22b",
    "23:",
    "cmp r8, 32",
    "jb 25f",
    "24:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovntdq ymmword ptr [rcx], ymm0",
    "add rdx, 32",
    "add rcx, 32",
    "sub r8, 32",
    "cmp r8, 32",
    "jae 24b",
    "25:",
    "cmp r8, 8",
    "jb 27f",
    "26:",
    "mov rax, qword ptr [rdx]",
    "mov qword ptr [rcx], rax",
    "add rdx, 8",
    "add rcx, 8",
    "sub r8, 8",
    "cmp r8, 8",
    "jae 26b",
    "27:",
    "test r8, r8",
    "jz victory_safe_copy_wc_after",
    "28:",
    "mov al, byte ptr [rdx]",
    "mov byte ptr [rcx], al",
    "inc rdx",
    "inc rcx",
    "dec r8",
    "jnz 28b",
    "victory_safe_copy_wc_after:",
    "sfence",
    "vzeroupper",
    "mov eax, 1",
    "ret",
    "victory_safe_copy_wc_failed:",
    "sfence",
    "vzeroupper",
    "xor eax, eax",
    "ret",
    ".globl victory_safe_copy_wc_nofence",
    ".globl victory_safe_copy_wc_nofence_at",
    ".globl victory_safe_copy_wc_nofence_after",
    ".globl victory_safe_copy_wc_nofence_failed",
    // Like `victory_safe_copy_wc`, omitting the trailing `sfence` so a worker
    // copying dozens of 4 KiB slices into write-combined BAR memory can flush
    // once with a single `_mm_sfence()` at the end of its batch.
    "victory_safe_copy_wc_nofence:",
    "victory_safe_copy_wc_nofence_at:",
    "cmp r8, 256",
    "jb 35f",
    "mov r9, rcx",
    "neg r9",
    "and r9, 31",
    "jz 31f",
    "sub r8, r9",
    "30:",
    "mov al, byte ptr [rdx]",
    "mov byte ptr [rcx], al",
    "inc rdx",
    "inc rcx",
    "dec r9",
    "jnz 30b",
    "31:",
    "cmp r8, 128",
    "jb 33f",
    "32:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovdqu ymm1, ymmword ptr [rdx + 32]",
    "vmovdqu ymm2, ymmword ptr [rdx + 64]",
    "vmovdqu ymm3, ymmword ptr [rdx + 96]",
    "vmovntdq ymmword ptr [rcx], ymm0",
    "vmovntdq ymmword ptr [rcx + 32], ymm1",
    "vmovntdq ymmword ptr [rcx + 64], ymm2",
    "vmovntdq ymmword ptr [rcx + 96], ymm3",
    "add rdx, 128",
    "add rcx, 128",
    "sub r8, 128",
    "cmp r8, 128",
    "jae 32b",
    "33:",
    "cmp r8, 32",
    "jb 35f",
    "34:",
    "vmovdqu ymm0, ymmword ptr [rdx]",
    "vmovntdq ymmword ptr [rcx], ymm0",
    "add rdx, 32",
    "add rcx, 32",
    "sub r8, 32",
    "cmp r8, 32",
    "jae 34b",
    "35:",
    "cmp r8, 8",
    "jb 37f",
    "36:",
    "mov rax, qword ptr [rdx]",
    "mov qword ptr [rcx], rax",
    "add rdx, 8",
    "add rcx, 8",
    "sub r8, 8",
    "cmp r8, 8",
    "jae 36b",
    "37:",
    "test r8, r8",
    "jz victory_safe_copy_wc_nofence_after",
    "38:",
    "mov al, byte ptr [rdx]",
    "mov byte ptr [rcx], al",
    "inc rdx",
    "inc rcx",
    "dec r8",
    "jnz 38b",
    "victory_safe_copy_wc_nofence_after:",
    "vzeroupper",
    "mov eax, 1",
    "ret",
    "victory_safe_copy_wc_nofence_failed:",
    "vzeroupper",
    "xor eax, eax",
    "ret",
);

unsafe extern "system" {
    fn victory_safe_copy(dst: *mut u8, src: *const u8, len: usize, small: usize) -> u32;
    fn victory_safe_copy_at();
    fn victory_safe_copy_after();
    fn victory_safe_copy_failed();
    fn victory_safe_put(dst: *mut u8, was: *const u8, now: *const u8, blocks: usize) -> u32;
    fn victory_safe_put_at();
    fn victory_safe_put_after();
    fn victory_safe_put_failed();
    fn victory_safe_merge(title: *mut u8, now: *const u8, held: *mut u8, blocks: usize, counts: *mut [u64; 2]) -> usize;
    fn victory_safe_merge_at();
    fn victory_safe_merge_after();
    fn victory_safe_merge_failed();
    fn victory_safe_changed(title: *const u8, seen: *mut u8, records: usize, bits: *mut u64) -> u32;
    fn victory_safe_changed_at();
    fn victory_safe_changed_after();
    fn victory_safe_changed_failed();
    fn victory_safe_page_diff_copy(title: *const u8, seen: *mut u8, blocks128: usize) -> u32;
    fn victory_safe_diff_copy_at();
    fn victory_safe_diff_copy_after();
    fn victory_safe_diff_copy_failed();
    fn victory_safe_copy_wc(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_safe_copy_wc_at();
    fn victory_safe_copy_wc_after();
    fn victory_safe_copy_wc_failed();
    fn victory_safe_copy_wc_nofence(dst: *mut u8, src: *const u8, len: usize) -> u32;
    fn victory_safe_copy_wc_nofence_at();
    fn victory_safe_copy_wc_nofence_after();
    fn victory_safe_copy_wc_nofence_failed();
}

/// The records of 32 bytes at `title` (`records` of them) that differ from
/// those in `seen`: each is read once, goes over the one in `seen`, and gets
/// its bit in `bits` (record n: bit n % 64 of word n / 64). False if a page
/// of title memory could not be read: then the records before it are done,
/// and the others are as they were.
///
/// # Safety
/// `seen` holds `records * 32` bytes of ours that nothing else reads or
/// writes meanwhile, and `bits` at least `records.div_ceil(64)` words, all
/// 0; `title` is as [`copy`]'s source. [`on`] must have been asked.
pub(crate) unsafe fn changed(title: *const u8, seen: *mut u8, records: usize, bits: &mut [u64]) -> bool {
    assert!(bits.len() >= records.div_ceil(64));
    // SAFETY: a fault reading title memory leaves through the failing exit
    // ([`failing_exit`]); the rest is the caller's.
    unsafe { victory_safe_changed(title, seen, records, bits.as_mut_ptr()) != 0 }
}

/// Compares `len` bytes (a multiple of 128, e.g. one 4 KiB page) of `title`
/// against `seen` without maintaining a per-32B bitmask: each byte of `title`
/// is read at most once, and on the first differing 128B block the rest of the
/// range is bulk-copied into `seen`. Returns `(ok, changed)` where `ok` is
/// `false` if reading `title` faulted and `changed` records whether any bytes
/// differed (even before a later fault).
///
/// # Safety
/// `len` must be a multiple of 128; `seen` must hold `len` writable bytes of
/// ours with exclusive access; `title` is as [`copy`]'s source. [`on`] must
/// have been asked.
pub(crate) unsafe fn page_diff_copy(title: *const u8, seen: *mut u8, len: usize) -> (bool, bool) {
    debug_assert!(len.is_multiple_of(128));
    // SAFETY: a fault reading title memory leaves through `failing_exit`;
    // `seen` and `len` are guaranteed by the caller.
    let rc = unsafe { victory_safe_page_diff_copy(title, seen, len / 128) };
    (rc >= 2, (rc & 1) != 0)
}

/// What [`merge`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Merged {
    /// Blocks of 32 bytes in which the card's bytes were new.
    pub(crate) new: u64,
    /// Exact bytes stored in title memory.
    pub(crate) bytes: u64,
    /// Whether title memory could be read and written wherever it had to be.
    pub(crate) there: bool,
}

/// What shaders wrote goes into title memory: every byte of `now` that
/// differs from the one in `held` goes to `title` and into `held`, every
/// other byte of both stays as it is. Title memory is read 32 bytes at a
/// time, each just before what changes of them is stored, and only the
/// dwords that change are stored (at ends that are no dword's, bytes): the
/// title's own threads may be writing those beside them.
///
/// Where title memory cannot be read or written, the rest of `held` takes
/// `now` if `take` says so (the caller has the card's bytes nowhere else),
/// else it stays.
///
/// # Safety
/// `now` and `held` are `len` bytes of ours, not overlapping, that nothing
/// else writes (but for `now` the card: it is read once); `title` is as
/// [`copy`]'s. The stretch lies in one page of 4 KiB of title memory. [`on`]
/// must have been asked.
pub(crate) unsafe fn merge(title: *mut u8, now: *const u8, held: *mut u8, len: usize, take: bool) -> Merged {
    let mut out = Merged { there: true, ..Merged::default() };
    let mut at = 0;
    while at < len {
        let address = title.addr() + at;
        let left = len - at;
        if !address.is_multiple_of(4) || left < 4 {
            // A dword only partly in the stretch: its bytes one by one.
            // SAFETY: inside the stretch.
            unsafe {
                let byte = now.add(at).read_volatile();
                let mut there = 0u8;
                if byte != held.add(at).read() {
                    out.new += 1;
                    let mut ok = copy(&mut there, title.add(at), 1);
                    if ok && there != byte {
                        ok = copy(title.add(at), &byte, 1);
                        out.bytes += u64::from(ok);
                    }
                    out.there &= ok;
                    if ok || take {
                        held.add(at).write(byte);
                    }
                }
            }
            at += 1;
            continue;
        }
        let into = address % 32;
        let mut counts = [0u64; 2];
        if into != 0 || left < 32 {
            // Part of a block: in a block of its own, equal beside the part.
            let n = (32 - into).min(left) & !3;
            let (mut new, mut old) = ([0u8; 32], [0u8; 32]);
            // SAFETY: inside the stretch; the block of title memory around
            // it lies in the same page, and nothing of it outside the part
            // is stored (the two arrays are equal there).
            unsafe {
                std::ptr::copy_nonoverlapping(now.add(at), new.as_mut_ptr().add(into), n);
                std::ptr::copy_nonoverlapping(held.add(at), old.as_mut_ptr().add(into), n);
                let stuck = victory_safe_merge(title.wrapping_add(at).wrapping_sub(into), new.as_ptr(), old.as_mut_ptr(), 1, &mut counts);
                out.there &= stuck == 0;
                let from = if stuck != 0 && take { new.as_ptr() } else { old.as_ptr() };
                std::ptr::copy_nonoverlapping(from.add(into), held.add(at), n);
            }
            at += n;
        } else {
            let blocks = left / 32;
            // SAFETY: whole blocks of the stretch.
            let stuck = unsafe { victory_safe_merge(title.add(at), now.add(at), held.add(at), blocks, &mut counts) };
            if stuck != 0 {
                out.there = false;
                if take {
                    let from = at + (blocks - stuck) * 32;
                    // SAFETY: the blocks that were not done.
                    unsafe { std::ptr::copy_nonoverlapping(now.add(from), held.add(from), stuck * 32) };
                }
            }
            at += blocks * 32;
        }
        out.new += counts[0];
        out.bytes += counts[1];
    }
    out
}

/// Whether the `len` bytes at `a` and `b` differ.
///
/// # Safety
/// Both are `len` bytes that can be read; the card may be writing them.
pub(crate) unsafe fn differ(a: *const u8, b: *const u8, len: usize) -> bool {
    use std::arch::x86_64::{__m256i, _mm256_loadu_si256, _mm256_or_si256, _mm256_setzero_si256, _mm256_testz_si256, _mm256_xor_si256};
    /// # Safety
    /// [`differ`]'s; the processor has AVX2 (as the code above assumes).
    #[target_feature(enable = "avx2")]
    unsafe fn blocks(a: *const u8, b: *const u8, n: usize) -> bool {
        let mut at = 0;
        while at < n {
            let mut any = _mm256_setzero_si256();
            for k in at..n.min(at + 4) {
                // SAFETY: block `k`, inside both.
                let (x, y) = unsafe {
                    (_mm256_loadu_si256(a.add(k * 32).cast::<__m256i>()), _mm256_loadu_si256(b.add(k * 32).cast::<__m256i>()))
                };
                any = _mm256_or_si256(any, _mm256_xor_si256(x, y));
            }
            if _mm256_testz_si256(any, any) == 0 {
                return true;
            }
            at += 4;
        }
        false
    }
    // SAFETY: the caller's.
    if unsafe { blocks(a, b, len / 32) } {
        return true;
    }
    // SAFETY: the bytes behind the blocks.
    (len / 32 * 32..len).any(|i| unsafe { a.add(i).read_volatile() != b.add(i).read_volatile() })
}

/// Puts `now` at `dst` where it differs from `was`, whole dwords (as `dst`
/// is aligned) and not a byte beside them: other threads may be writing
/// those. At the ends, single bytes of a dword only partly in the stretch.
/// False if a page could not be written; then some may have been.
///
/// # Safety
/// As [`copy`]'s.
pub(crate) unsafe fn put_changed(dst: *mut u8, was: &[u8], now: &[u8]) -> bool {
    assert_eq!(was.len(), now.len());
    let n = now.len();
    let head = dst.addr().wrapping_neg() & 3;
    let head = head.min(n);
    let blocks = (n - head) / 32;
    let tail = head + blocks * 32;
    let mut all = true;
    if blocks > 0 {
        // SAFETY: the two slices hold the blocks; the destination's faults
        // leave through the failing exit.
        all &= unsafe { victory_safe_put(dst.add(head), was[head..].as_ptr(), now[head..].as_ptr(), blocks) != 0 };
    }
    let single = |from: usize, to: usize| {
        let mut all = true;
        let mut i = from;
        while i < to {
            // A whole aligned dword, or the bytes there are of one.
            let len = (4 - (dst.addr() + i) % 4).min(to - i);
            if was[i..i + len] != now[i..i + len] {
                // SAFETY: inside the stretch.
                all &= unsafe { copy(dst.add(i), now[i..].as_ptr(), len) };
            }
            i += len;
        }
        all
    };
    all &= single(0, head);
    all &= single(tail, n);
    all
}

/// Ensures the VEH handler for in-process safe copies is installed and returns `true`.
pub(crate) fn on() -> bool {
    static INSTALLED: std::sync::Once = std::sync::Once::new();
    INSTALLED.call_once(crate::watch::install);
    true
}

/// Copies `len` bytes. False if a page of the source cannot be read or one
/// of the destination cannot be written; then some of the bytes may have
/// been copied.
///
/// # Safety
/// Of the two ranges, what is not title memory must be valid, and no Rust
/// reference may cover the destination. [`on`] must have been asked.
pub(crate) unsafe fn copy(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // SAFETY: a fault on either side leaves through the failing exit
    // ([`failing_exit`]); the rest is the caller's.
    unsafe { victory_safe_copy(dst, src, len, small_copy()) != 0 }
}

/// Like [`copy`], using 32B-aligned AVX2 non-temporal streaming stores
/// (`vmovntdq` + `sfence`) for lengths `>= 256` bytes into write-combined
/// memory such as `D3D12_HEAP_TYPE_GPU_UPLOAD` BAR windows.
///
/// # Safety
/// Same requirements as [`copy`].
pub(crate) unsafe fn copy_wc(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // SAFETY: a fault on either side leaves through `victory_safe_copy_wc_failed`
    // (or `victory_safe_copy_failed` for `< 256` bytes); the rest is the caller's.
    unsafe { victory_safe_copy_wc(dst, src, len) != 0 }
}

/// Like [`copy_wc`], omitting the per-call `sfence` so a caller streaming many
/// slices into write-combined BAR memory can execute a single `_mm_sfence()`
/// after its batch completes and strictly before publishing or submitting.
///
/// # Safety
/// Same requirements as [`copy_wc`]; the caller must issue `_mm_sfence()` on
/// the same thread before any other thread or GPU reads the written bytes.
pub(crate) unsafe fn copy_wc_nofence(dst: *mut u8, src: *const u8, len: usize) -> bool {
    // SAFETY: a fault on either side leaves through `victory_safe_copy_wc_nofence_failed`
    // (or `victory_safe_copy_failed` for `< 256` bytes); the rest is the caller's.
    unsafe { victory_safe_copy_wc_nofence(dst, src, len) != 0 }
}

/// Copies under this many bytes go by SSE2 moves, the rest by `rep movsb`
/// (`VICTORY_SMALL_COPY=<bytes>`, 1024; `0`: all by `rep movsb`, as before).
/// On a Ryzen 7 3700X `rep movsb` copied 256-byte pieces at 3.9-6.0 GB/s
/// and a plain memcpy at 15-16 GB/s; from 4 KiB the two were alike.
fn small_copy() -> usize {
    static BYTES: OnceLock<usize> = OnceLock::new();
    *BYTES.get_or_init(|| {
        std::env::var("VICTORY_SMALL_COPY").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(1024)
    })
}

/// For the fault handler: where a fault at instruction `at` is to go on, if
/// it is [`copy`]'s. `is_write` is `true` on `EXCEPTION_ACCESS_VIOLATION` write
/// faults so destination-only WC stores (`victory_safe_copy_wc_nofence`) are
/// never misclassified as recoverable source read faults.
pub(crate) fn failing_exit(at: usize, is_write: bool) -> Option<usize> {
    let (from, to) = (victory_safe_copy_at as *const () as usize, victory_safe_copy_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_copy_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_put_at as *const () as usize, victory_safe_put_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_put_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_changed_at as *const () as usize, victory_safe_changed_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_changed_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_diff_copy_at as *const () as usize, victory_safe_diff_copy_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_diff_copy_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_copy_wc_at as *const () as usize, victory_safe_copy_wc_after as *const () as usize);
    if (from..to).contains(&at) {
        return Some(victory_safe_copy_wc_failed as *const () as usize);
    }
    let (from, to) = (
        victory_safe_copy_wc_nofence_at as *const () as usize,
        victory_safe_copy_wc_nofence_after as *const () as usize,
    );
    if !is_write && (from..to).contains(&at) {
        return Some(victory_safe_copy_wc_nofence_failed as *const () as usize);
    }
    let (from, to) = (victory_safe_merge_at as *const () as usize, victory_safe_merge_after as *const () as usize);
    (from..to).contains(&at).then_some(victory_safe_merge_failed as *const () as usize)
}

#[cfg(test)]
#[path = "../tests/unit/safecopy.rs"]
mod tests;
