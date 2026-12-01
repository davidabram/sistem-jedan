//! WASM entry point for the System1 platform.
//!
//! Adapted from the Roc 0.1.0 `echo_platform/echo.zig`. It is copied next to
//! `runner.zig` in the pinned upstream tree at build time, reuses the echo
//! compile-and-run pipeline, and only adds the hosted functions that forward
//! System1 requests, final output and diagnostics to the Rust host.
//!
//! `compileAndRun` returns the `main!` exit code (0 success, 1 `main!` returned
//! an error), 253 for a runtime error, 254 when the compiler arena is exhausted
//! and 255 for any other compilation failure.
//!
//! Host imports (module "env"):
//!   diagnostic_write(ptr, len)
//!   output_write(ptr, len) -> status (0 accepted, 1 invalid JSON, 2 too large)
//!   system1_request(ptr, len) -> response length
//!   system1_response(ptr, capacity) -> bytes copied
//!
//! A request envelope is `u32 count` followed by `count` frames of
//! `u32 len, bytes`. A response envelope is `u32 count` followed by `count`
//! frames of `u8 status, u32 len, bytes, u32 len, bytes`: status 1 carries the
//! decision response JSON in the first string, status 0 carries an error kind
//! and message. All integers are little-endian.

const std = @import("std");
const builtin = @import("builtin");
const compiled_builtins = @import("compiled_builtins");
const reporting = @import("reporting");
const echo_platform = @import("echo_platform");
const runner = @import("runner.zig");

const WasmFilesystem = @import("WasmFilesystem.zig");

const Allocator = std.mem.Allocator;
const Diagnostics = runner.Diagnostics;
const RocOps = echo_platform.host_abi.RocOps;
const RocStr = echo_platform.RocStr;
const RocList = echo_platform.RocList;
const HostedFn = echo_platform.host_abi.HostedFn;

const REPORT_WIDTH: u32 = 64;
const MAX_SOURCE_LEN = 64 * 1024;
const RUNTIME_ERROR: u8 = 253;
const OUT_OF_MEMORY: u8 = 254;
const COMPILATION_FAILED: u8 = 255;

pub const roc_compressed_builtins = @import("compressed_builtins");

pub const std_options: std.Options = .{
    .log_level = .warn,
    .logFn = logFn,
};

fn logFn(comptime level: std.log.Level, comptime scope: @TypeOf(.enum_literal), comptime format: []const u8, args: anytype) void {
    if (comptime builtin.target.os.tag == .freestanding) {
        return;
    }
    std.log.defaultLog(level, scope, format, args);
}

// Same 128 MiB compiler arena as echo.wasm; see echo.zig.
var wasm_heap_memory: [128 * 1024 * 1024]u8 align(16) = undefined;
var fba: std.heap.FixedBufferAllocator = undefined;
var allocator: Allocator = undefined;
var source_copy_buf: [MAX_SOURCE_LEN]u8 = undefined;
var wasm_ctx: WasmFilesystem.WasmContext = .{};

const host = struct {
    extern "env" fn diagnostic_write(ptr: [*]const u8, len: usize) void;
    extern "env" fn output_write(ptr: [*]const u8, len: usize) u32;
    extern "env" fn system1_request(ptr: [*]const u8, len: usize) u32;
    extern "env" fn system1_response(ptr: [*]u8, capacity: usize) u32;
};

// --- Platform ---

const platform = runner.Platform{
    .header = "app [main!] { pf: platform \"./.roc_echo_platform/main.roc\" }\n\n" ++
        "import pf.System1\nimport pf.Output\n\n",
    .footer = "\n",
    .main_source = @embedFile("system1/main.roc"),
    .modules = &.{
        .{ .name = "Host", .content = @embedFile("system1/Host.roc") },
        .{ .name = "Output", .content = @embedFile("system1/Output.roc") },
        .{ .name = "System1", .content = @embedFile("system1/System1.roc") },
    },
    // Dispatch order is the alphabetical order of the hosted section in main.roc.
    .hosted_fns = &.{
        echo_platform.host_abi.hostedFn(&hostedDecide),
        echo_platform.host_abi.hostedFn(&hostedDiagnostic),
        echo_platform.host_abi.hostedFn(&hostedWrite),
    },
};

// --- Hosted functions ---
//
// On wasm32 the interpreter calls hosted functions through the uniform
// `(args, ret)` ABI: arguments are packed in Roc layout order into `args` and
// the result must be written to `ret` in its Roc layout. Ownership of
// refcounted arguments transfers to the hosted function, which must decref
// them. Returned strings and lists are allocated through `RocOps`, so the Roc
// program owns them with a refcount of one.

const DecisionError = extern struct {
    kind: RocStr,
    message: RocStr,
};

/// Roc layout of `Try(Str, { kind : Str, message : Str })`. Tags are ordered
/// alphabetically, so `Err` is 0 and `Ok` is 1.
const Decision = extern struct {
    payload: extern union {
        err: DecisionError,
        ok: RocStr,
    },
    tag: u8,
};

fn ops() *RocOps {
    return echo_platform.g_roc_ops.?;
}

fn fail(comptime message: []const u8) noreturn {
    const line = "system1 platform: " ++ message ++ "\n";
    host.diagnostic_write(line.ptr, line.len);
    @trap();
}

fn decrefStr(_: ?*anyopaque, element: ?[*]u8) callconv(.c) void {
    const str: *RocStr = @ptrCast(@alignCast(element.?));
    str.decref(ops());
}

/// `Host.decide! : List(Str) => List(Try(Str, { kind : Str, message : Str }))`
fn hostedDecide(args: [*]u8, ret: [*]u8) callconv(.c) void {
    const requests: RocList = @as(*const RocList, @ptrCast(@alignCast(args))).*;
    const items: []const RocStr = if (requests.elements(RocStr)) |elements| elements[0..requests.len()] else &.{};

    const envelope = encodeRequests(items);
    requests.decref(@alignOf(RocStr), @sizeOf(RocStr), true, null, &decrefStr, ops());
    const response_len = host.system1_request(envelope.ptr, envelope.len);
    std.heap.wasm_allocator.free(envelope);

    const response = std.heap.wasm_allocator.alloc(u8, response_len) catch fail("cannot allocate the response buffer");
    defer std.heap.wasm_allocator.free(response);
    if (host.system1_response(response.ptr, response.len) != response_len) fail("response length changed");

    const result: *RocList = @ptrCast(@alignCast(ret));
    result.* = decodeResponses(response);
}

fn encodeRequests(items: []const RocStr) []u8 {
    var total: usize = 4;
    for (items) |*item| {
        total = std.math.add(usize, total, 4 + item.len()) catch fail("request envelope overflows");
    }
    const envelope = std.heap.wasm_allocator.alloc(u8, total) catch fail("cannot allocate the request envelope");
    var offset: usize = 0;
    writeU32(envelope, &offset, items.len);
    for (items) |*item| {
        const bytes = item.asSlice();
        writeU32(envelope, &offset, bytes.len);
        @memcpy(envelope[offset..][0..bytes.len], bytes);
        offset += bytes.len;
    }
    return envelope;
}

fn decodeResponses(response: []const u8) RocList {
    var offset: usize = 0;
    const count = readU32(response, &offset);
    if (count > response.len / 9) fail("response count exceeds the envelope");
    const list = RocList.list_allocate(@alignOf(Decision), count, @sizeOf(Decision), true, ops());
    if (list.elements(Decision)) |decisions| {
        for (decisions[0..count]) |*decision| {
            if (offset >= response.len) fail("truncated response frame");
            const status = response[offset];
            offset += 1;
            const first = readStr(response, &offset);
            const second = readStr(response, &offset);
            decision.* = switch (status) {
                0 => .{ .payload = .{ .err = .{ .kind = first, .message = second } }, .tag = 0 },
                1 => blk: {
                    if (second.len() != 0) fail("unexpected data in a successful response frame");
                    break :blk .{ .payload = .{ .ok = first }, .tag = 1 };
                },
                else => fail("unknown response status"),
            };
        }
    }
    if (offset != response.len) fail("trailing bytes in the response envelope");
    return list;
}

fn readStr(bytes: []const u8, offset: *usize) RocStr {
    const len = readU32(bytes, offset);
    if (len > bytes.len - offset.*) fail("truncated response string");
    const slice = bytes[offset.*..][0..len];
    offset.* += len;
    if (!std.unicode.utf8ValidateSlice(slice)) fail("response string is not valid UTF-8");
    return RocStr.fromSlice(slice, ops());
}

fn readU32(bytes: []const u8, offset: *usize) u32 {
    if (bytes.len - offset.* < 4) fail("truncated response length");
    const value = std.mem.readInt(u32, bytes[offset.*..][0..4], .little);
    offset.* += 4;
    return value;
}

fn writeU32(bytes: []u8, offset: *usize, value: usize) void {
    std.mem.writeInt(u32, bytes[offset.*..][0..4], @intCast(value), .little);
    offset.* += 4;
}

/// `Host.diagnostic! : Str => {}`
fn hostedDiagnostic(args: [*]u8, _: [*]u8) callconv(.c) void {
    const message: RocStr = @as(*const RocStr, @ptrCast(@alignCast(args))).*;
    defer message.decref(ops());
    const bytes = message.asSlice();
    host.diagnostic_write(bytes.ptr, bytes.len);
}

/// `Host.write! : Str => U32`
fn hostedWrite(args: [*]u8, ret: [*]u8) callconv(.c) void {
    const output: RocStr = @as(*const RocStr, @ptrCast(@alignCast(args))).*;
    defer output.decref(ops());
    const bytes = output.asSlice();
    @as(*u32, @ptrCast(@alignCast(ret))).* = host.output_write(bytes.ptr, bytes.len);
}

// --- Diagnostics ---

fn writeDiagnostic(_: ?*anyopaque, msg: []const u8) void {
    host.diagnostic_write(msg.ptr, msg.len);
}

fn emitReport(_: ?*anyopaque, gpa: Allocator, report: *reporting.Report) void {
    var diag_writer: std.Io.Writer.Allocating = .init(gpa);
    defer diag_writer.deinit();
    var config = reporting.ReportingConfig.initColorTerminal();
    config.color_preference = .never;
    config.is_tty = false;
    config.max_line_width = REPORT_WIDTH;
    reporting.renderReportToPlain(report, &diag_writer.writer, config) catch return;
    const output = diag_writer.written();
    if (output.len > 0) {
        host.diagnostic_write(output.ptr, output.len);
    }
}

const diagnostics_vtable = Diagnostics.VTable{
    .write = &writeDiagnostic,
    .emitReport = &emitReport,
};

// --- Exported WASM API (echo.wasm contract with distinct failure codes) ---

export fn init() void {
    fba = std.heap.FixedBufferAllocator.init(&wasm_heap_memory);
    allocator = fba.allocator();
}

export fn allocateBuffer(size: usize) ?[*]u8 {
    const buf = allocator.alloc(u8, size) catch return null;
    return buf.ptr;
}

export fn compileAndRun(source_ptr: [*]const u8, source_len: usize) u8 {
    if (source_len > source_copy_buf.len) return COMPILATION_FAILED;
    @memcpy(source_copy_buf[0..source_len], source_ptr[0..source_len]);
    return compileAndRunInner(source_copy_buf[0..source_len]) catch |err| switch (err) {
        error.EvaluationFailed => RUNTIME_ERROR,
        error.OutOfMemory => OUT_OF_MEMORY,
        else => COMPILATION_FAILED,
    };
}

fn compileAndRunInner(source: []const u8) (runner.RunEchoError || error{CorruptEmbeddedBuiltins})!u8 {
    compiled_builtins.decompress() catch |err| {
        writeDiagnostic(null, "system1: failed to decompress the embedded builtins\n");
        return err;
    };

    fba.reset();
    allocator = fba.allocator();
    wasm_ctx.setFilename(allocator, (runner.Paths{}).app_abs);
    const wasm_std_io: std.Io = std.Io.failing;

    return runner.runEcho(.{
        .runtime_fba = &fba,
        .fallback_io = WasmFilesystem.wasm(&wasm_ctx, allocator, wasm_std_io),
        .std_io = wasm_std_io,
        .source = source,
        .extras = &.{},
        .diagnostics = .{ .ctx = null, .vtable = &diagnostics_vtable },
        .platform = platform,
    });
}
