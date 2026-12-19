#!/usr/bin/env node
// Signs Riff's release files so the app can tell its own updates from anything else.
//
// The app only installs an update whose `<file>.sig` (a detached Ed25519 signature of the
// file's bytes, 64 raw bytes) verifies against a public key built into it
// (apps/riff/assets/update-key.hex). See docs/RELEASING.md.
//
//   node scripts/riff-release-sign.mjs keygen --out <path>     new key: the private key goes to
//                                                              <path>, the public key is printed
//   node scripts/riff-release-sign.mjs public [--key <path>]   print the public key of a private key
//   node scripts/riff-release-sign.mjs sign <file>... [--key <path>]     write <file>.sig
//   node scripts/riff-release-sign.mjs verify <file>... --pub <hex | path>   check <file>.sig
//
// The private key is the 32-byte Ed25519 seed as 64 hex characters: in the file `--key`
// names, or in the environment variable RIFF_SIGNING_KEY. It is never printed.
//
// Node.js built-ins only.

import { createPrivateKey, createPublicKey, randomBytes, sign, verify } from "node:crypto";
import { chmodSync, existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { dirname, resolve } from "node:path";
import { pathToFileURL } from "node:url";

/// What comes before the 32-byte seed in a PKCS#8 Ed25519 private key, and before the
/// 32-byte key in an SPKI public key (RFC 8410).
const PKCS8_PREFIX = Buffer.from("302e020100300506032b657004220420", "hex");
const SPKI_PREFIX = Buffer.from("302a300506032b6570032100", "hex");

class Failure extends Error {}

/// 32 bytes from 64 hex characters, or a Failure that names `what` (never the text).
function hex32(text, what) {
    const hex = text.trim();
    if (!/^[0-9a-fA-F]{64}$/.test(hex)) {
        throw new Failure(`${what} must be 64 hex characters (32 bytes)`);
    }
    return Buffer.from(hex, "hex");
}

export function privateKeyFromSeed(seed) {
    return createPrivateKey({ key: Buffer.concat([PKCS8_PREFIX, seed]), format: "der", type: "pkcs8" });
}

/// The public key of a private key, as 64 hex characters.
export function publicHex(privateKey) {
    const spki = createPublicKey(privateKey).export({ format: "der", type: "spki" });
    return spki.subarray(spki.length - 32).toString("hex");
}

function publicKeyFromHex(hex) {
    return createPublicKey({ key: Buffer.concat([SPKI_PREFIX, hex32(hex, "the public key")]), format: "der", type: "spki" });
}

/// The public keys in a key file as the app reads it: one per line, `#` starts a comment.
export function publicKeysIn(text) {
    return text
        .split(/\r?\n/)
        .map((line) => line.split("#")[0].trim())
        .filter((line) => line.length > 0);
}

/// The private key: from `--key <path>`, else RIFF_SIGNING_KEY.
function loadPrivateKey(options) {
    if (options.key) {
        if (!existsSync(options.key)) throw new Failure(`no key file at ${options.key}`);
        return privateKeyFromSeed(hex32(readFileSync(options.key, "utf8"), `the key in ${options.key}`));
    }
    const env = process.env.RIFF_SIGNING_KEY;
    if (!env || !env.trim()) throw new Failure("no signing key: set RIFF_SIGNING_KEY or pass --key <path>");
    return privateKeyFromSeed(hex32(env, "RIFF_SIGNING_KEY"));
}

/// Sign `file`, writing `<file>.sig`. The signature is checked before it is written.
export function signFile(file, privateKey) {
    const data = readFileSync(file);
    const signature = sign(null, data, privateKey);
    if (signature.length !== 64 || !verify(null, data, createPublicKey(privateKey), signature)) {
        throw new Failure(`the signature made for ${file} does not verify`);
    }
    writeFileSync(`${file}.sig`, signature);
    return `${file}.sig`;
}

/// Whether `<file>.sig` is a signature of `file` by one of `publicKeys` (hex).
export function verifyFile(file, publicKeys) {
    if (!existsSync(`${file}.sig`)) return false;
    const signature = readFileSync(`${file}.sig`);
    if (signature.length !== 64) return false;
    const data = readFileSync(file);
    return publicKeys.some((hex) => verify(null, data, publicKeyFromHex(hex), signature));
}

function parse(argv) {
    const options = { files: [] };
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        if (arg === "--out" || arg === "--key" || arg === "--pub") {
            const value = argv[++i];
            if (value === undefined) throw new Failure(`${arg} needs a value`);
            options[arg.slice(2)] = value;
        } else if (arg === "--force") {
            options.force = true;
        } else if (arg.startsWith("--")) {
            throw new Failure(`unknown option ${arg}`);
        } else {
            options.files.push(arg);
        }
    }
    return options;
}

function keygen(options) {
    if (!options.out) throw new Failure("keygen needs --out <path> for the private key");
    const out = resolve(options.out);
    if (existsSync(out) && !options.force) {
        throw new Failure(`${out} exists: a key is not overwritten (pass --force to replace it)`);
    }
    const seed = randomBytes(32);
    mkdirSync(dirname(out), { recursive: true });
    // Readable by its owner only, where the system has such a thing.
    writeFileSync(out, `${seed.toString("hex")}\n`, { mode: 0o600 });
    try {
        chmodSync(out, 0o600);
    } catch {
        // Windows: the folder's own permissions apply.
    }
    console.log(publicHex(privateKeyFromSeed(seed)));
}

function main(argv) {
    const [command, ...rest] = argv;
    const options = parse(rest);
    switch (command) {
        case "keygen":
            keygen(options);
            return 0;
        case "public":
            console.log(publicHex(loadPrivateKey(options)));
            return 0;
        case "sign": {
            if (options.files.length === 0) throw new Failure("sign needs at least one file");
            const key = loadPrivateKey(options);
            for (const file of options.files) {
                if (!existsSync(file)) throw new Failure(`no file at ${file}`);
                console.log(`signed ${file} -> ${signFile(file, key)}`);
            }
            console.log(`public key ${publicHex(key)}`);
            return 0;
        }
        case "verify": {
            if (options.files.length === 0) throw new Failure("verify needs at least one file");
            if (!options.pub) throw new Failure("verify needs --pub <hex | key file>");
            const keys = existsSync(options.pub) ? publicKeysIn(readFileSync(options.pub, "utf8")) : [options.pub];
            if (keys.length === 0) throw new Failure(`no public key in ${options.pub}`);
            let bad = 0;
            for (const file of options.files) {
                const ok = existsSync(file) && verifyFile(file, keys);
                console.log(`${ok ? "ok " : "BAD"} ${file}`);
                bad += ok ? 0 : 1;
            }
            return bad === 0 ? 0 : 1;
        }
        default:
            console.error("usage: riff-release-sign.mjs keygen --out <path> | public [--key <path>] | sign <file>... [--key <path>] | verify <file>... --pub <hex | path>");
            return 2;
    }
}

if (process.argv[1] && import.meta.url === pathToFileURL(resolve(process.argv[1])).href) {
    try {
        process.exitCode = main(process.argv.slice(2));
    } catch (error) {
        if (!(error instanceof Failure)) throw error;
        console.error(`riff-release-sign: ${error.message}`);
        process.exitCode = 1;
    }
}
