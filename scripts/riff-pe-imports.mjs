#!/usr/bin/env node
// Lists the DLLs a Windows executable needs to start (its import table, and the
// delay-loaded ones marked "(delay)"), one per line.
//
//   node scripts/riff-pe-imports.mjs <file.exe>
//
// The release workflow uses it to see whether riff.exe needs files shipped beside it
// (WebView2Loader.dll, or a MinGW runtime, which a release build must not need).
// Node.js built-ins only.

import { readFileSync } from "node:fs";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

/// The names in a PE file's import and delay-import tables.
export function imports(bytes) {
    const fail = (why) => {
        throw new Error(`not a Windows executable: ${why}`);
    };
    if (bytes.length < 0x40 || bytes.readUInt16LE(0) !== 0x5a4d) fail("no MZ header");
    const pe = bytes.readUInt32LE(0x3c);
    if (pe + 24 > bytes.length || bytes.readUInt32LE(pe) !== 0x00004550) fail("no PE header");
    const sectionCount = bytes.readUInt16LE(pe + 6);
    const optionalSize = bytes.readUInt16LE(pe + 20);
    const optional = pe + 24;
    const magic = bytes.readUInt16LE(optional);
    // PE32+ (64-bit) has 16 more bytes before the data directories than PE32.
    const directories = optional + (magic === 0x20b ? 112 : magic === 0x10b ? 96 : fail("unknown optional header"));
    const directoryCount = bytes.readUInt32LE(directories - 4);
    const sections = [];
    for (let i = 0; i < sectionCount; i++) {
        const at = optional + optionalSize + 40 * i;
        sections.push({ size: Math.max(bytes.readUInt32LE(at + 8), bytes.readUInt32LE(at + 16)), rva: bytes.readUInt32LE(at + 12), raw: bytes.readUInt32LE(at + 20) });
    }
    const offset = (rva) => {
        const section = sections.find((s) => rva >= s.rva && rva < s.rva + s.size);
        return section ? rva - section.rva + section.raw : null;
    };
    const text = (rva) => {
        const start = offset(rva);
        if (start === null) return null;
        return bytes.toString("latin1", start, bytes.indexOf(0, start));
    };
    /// A table of `entry`-byte records ending in an empty one, with the name's RVA at `name`.
    const table = (index, entry, name) => {
        if (index >= directoryCount) return [];
        const rva = bytes.readUInt32LE(directories + 8 * index);
        let at = rva ? offset(rva) : null;
        const names = [];
        while (at !== null && at + entry <= bytes.length && bytes.subarray(at, at + entry).some((b) => b !== 0)) {
            const dll = text(bytes.readUInt32LE(at + name));
            if (dll) names.push(dll);
            at += entry;
        }
        return names;
    };
    return { needed: table(1, 20, 12), delayed: table(13, 32, 4) };
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
    const file = process.argv[2];
    if (!file) {
        console.error("usage: riff-pe-imports.mjs <file.exe>");
        process.exit(2);
    }
    try {
        const { needed, delayed } = imports(readFileSync(file));
        for (const dll of needed) console.log(dll);
        for (const dll of delayed) console.log(`${dll} (delay)`);
    } catch (error) {
        console.error(`riff-pe-imports: ${error.message}`);
        process.exit(1);
    }
}
