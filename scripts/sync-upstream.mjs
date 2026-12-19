#!/usr/bin/env node
// Brings upstream's changes (ytm-rs) into apps/riff.
//
// apps/riff was imported from ytm-rs at the commit apps/riff/UPSTREAM.md records
// (`upstream-commit: <sha>`). This lists what upstream has done since, and applies the
// diff of the imported paths onto apps/riff as a three-way merge, so Riff's own changes
// stay and upstream's fixes arrive.
//
//   node scripts/sync-upstream.mjs --check
//       Print how many commits upstream is ahead, and their subjects.
//       Exit 0: upstream is ahead. Exit 1: up to date. Exit 2: it couldn't be checked.
//
//   node scripts/sync-upstream.mjs [--dry-run]
//       Apply upstream's changes to apps/riff. With --dry-run, in a scratch worktree
//       that is thrown away: the same report, nothing changed here.
//       Exit 0: applied cleanly (or nothing to apply). Exit 1: some files conflict or
//       couldn't be patched. Exit 2: it couldn't run.
//
// Options:
//   --upstream <path>   use this clone of upstream instead of cloning it (it is only read)
//   --url <url>         where to clone upstream from (default: its GitHub repository)
//   --ref <rev>         the upstream commit to sync to (default: HEAD of the clone)
//   --force-record      record the new commit in UPSTREAM.md even with conflicts
//
// It never commits and never pushes: it leaves the changes in the working tree (staged
// where they merged) for a person to build, test and commit. It refuses to run when
// tracked files have uncommitted changes, or apps/riff has untracked files.
// The recorded commit is only moved forward when everything applied, or with
// --force-record.
//
// Node.js built-ins and `git` only. Works on Windows and Linux.

import { spawnSync } from "node:child_process";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join, resolve } from "node:path";

const UPSTREAM_URL = "https://github.com/grapedjuice/ytm-rs.git";
const APP = "apps/riff";
const RECORD = `${APP}/UPSTREAM.md`;
/// What was imported from upstream, and so what is synced. Its website, servers, docs
/// and workflows are not.
const IMPORTED = ["Cargo.toml", "Cargo.lock", "build.rs", "LICENSE", "src", "assets", "locales", "vendor", "installer", "linux", "macos"];
const RECORD_LINE = /^upstream-commit:[ \t]*([0-9a-f]{7,40})[ \t]*$/m;

class Failure extends Error {}

/// Run git in `cwd`. Returns { status, stdout, stderr }; throws only if git can't start.
function git(cwd, args, options = {}) {
    const result = spawnSync("git", ["-c", "core.quotepath=false", ...args], {
        cwd,
        encoding: options.binary ? "buffer" : "utf8",
        maxBuffer: 1024 * 1024 * 1024,
        input: options.input,
        env: { ...process.env, GIT_TERMINAL_PROMPT: "0", LC_ALL: "C", ...(options.env ?? {}) },
    });
    if (result.error) throw new Failure(`couldn't run git: ${result.error.message}`);
    return result;
}

/// Run git and return its output, or fail with what it said.
function must(cwd, args, options = {}) {
    const result = git(cwd, args, options);
    if (result.status !== 0) {
        throw new Failure(`git ${args.join(" ")} failed in ${cwd}:\n${String(result.stderr).trim()}`);
    }
    return options.binary ? result.stdout : result.stdout.trim();
}

function parse(argv) {
    const options = { check: false, dryRun: false, forceRecord: false, upstream: null, url: UPSTREAM_URL, ref: "HEAD" };
    for (let i = 0; i < argv.length; i++) {
        const arg = argv[i];
        const value = () => {
            if (argv[i + 1] === undefined) throw new Failure(`${arg} needs a value`);
            return argv[++i];
        };
        if (arg === "--check") options.check = true;
        else if (arg === "--dry-run") options.dryRun = true;
        else if (arg === "--force-record") options.forceRecord = true;
        else if (arg === "--upstream") options.upstream = resolve(value());
        else if (arg === "--url") options.url = value();
        else if (arg === "--ref") options.ref = value();
        else if (arg === "--help" || arg === "-h") options.help = true;
        else throw new Failure(`unknown option ${arg}`);
    }
    if (options.check && (options.dryRun || options.forceRecord)) throw new Failure("--check takes neither --dry-run nor --force-record");
    if (options.dryRun && options.forceRecord) throw new Failure("--dry-run records nothing: drop --force-record");
    return options;
}

/// The upstream commit UPSTREAM.md records.
function recorded(root) {
    const match = RECORD_LINE.exec(readFileSync(join(root, RECORD), "utf8"));
    if (!match) throw new Failure(`${RECORD} has no "upstream-commit: <sha>" line`);
    return match[1];
}

/// A clone of upstream to read: the one given, or a new one in `scratch`.
function upstreamClone(options, scratch) {
    if (options.upstream) {
        must(options.upstream, ["rev-parse", "--git-dir"]);
        return options.upstream;
    }
    const dir = join(scratch, "upstream");
    console.log(`cloning ${options.url}`);
    must(scratch, ["clone", "--quiet", "--no-checkout", options.url, dir]);
    return dir;
}

/// The full shas of the recorded commit and the one to sync to, in the clone.
function range(upstream, from, ref) {
    const resolveCommit = (rev) => {
        const result = git(upstream, ["rev-parse", "--verify", "--quiet", `${rev}^{commit}`]);
        return result.status === 0 ? result.stdout.trim() : null;
    };
    const base = resolveCommit(from);
    if (!base) {
        const shallow = must(upstream, ["rev-parse", "--is-shallow-repository"]) === "true";
        throw new Failure(
            `the recorded commit ${from} isn't in ${upstream}` + (shallow ? `: it is a shallow clone, run "git -C ${upstream} fetch --unshallow" first` : ""),
        );
    }
    const target = resolveCommit(ref);
    if (!target) throw new Failure(`${ref} isn't a commit in ${upstream}`);
    if (git(upstream, ["merge-base", "--is-ancestor", base, target]).status !== 0) {
        throw new Failure(`${target.slice(0, 12)} doesn't come after the recorded commit ${base.slice(0, 12)}: upstream's history was rewritten, or --ref is older`);
    }
    return { base, target };
}

/// Upstream's commits after `base` up to `target`, oldest first: "<short sha> <subject>".
function commitsBetween(upstream, base, target) {
    const out = must(upstream, ["log", "--reverse", "--format=%h %s", `${base}..${target}`]);
    return out ? out.split("\n") : [];
}

/// Files Riff renamed since the import, as upstream path -> Riff path (both relative to
/// the app): upstream's changes to the old name go to the new one.
function renames(root) {
    const imported = must(root, ["log", "--diff-filter=A", "--format=%H", "--", `${APP}/LICENSE`]).split("\n").filter(Boolean).pop();
    const map = new Map();
    if (!imported) return map;
    const out = must(root, ["diff", "-M", "--diff-filter=R", "--name-status", "-z", imported, "HEAD", "--", APP]);
    const fields = out.split("\0").filter((f) => f.length > 0);
    for (let i = 0; i + 2 < fields.length + 1; i += 3) {
        const [status, from, to] = fields.slice(i, i + 3);
        if (!status || !status.startsWith("R") || !from || !to) continue;
        map.set(from.slice(APP.length + 1), to.slice(APP.length + 1));
    }
    return map;
}

/// Upstream's diff of the imported paths, one patch per file, with paths Riff renamed
/// pointed at their new names. Each: { path (in the app), patch (bytes) }.
function patches(upstream, base, target, renamed) {
    const present = IMPORTED.filter((p) => [base, target].some((rev) => git(upstream, ["cat-file", "-e", `${rev}:${p}`]).status === 0));
    if (present.length === 0) return [];
    const diff = must(upstream, ["diff", "--binary", "--full-index", "--no-renames", "--no-color", "--no-ext-diff", base, target, "--", ...present], { binary: true });
    const marker = Buffer.from("diff --git ");
    const starts = [];
    for (let at = diff.indexOf(marker); at !== -1; at = diff.indexOf(marker, at + 1)) {
        if (at === 0 || diff[at - 1] === 0x0a) starts.push(at);
    }
    return starts.map((start, i) => {
        let patch = diff.subarray(start, starts[i + 1] ?? diff.length);
        const firstLine = patch.subarray(0, patch.indexOf(0x0a)).toString("utf8");
        const match = /^diff --git a\/(.+) b\/\1$/.exec(firstLine) ?? /^diff --git "a\/(.+)" "b\/\1"$/.exec(firstLine);
        let path = match ? match[1] : firstLine.slice(marker.length);
        const to = renamed.get(path);
        if (to) {
            // Only the header names the file; the hunks stay as they are.
            const headerEnd = (() => {
                const hunk = patch.indexOf(Buffer.from("\n@@ "));
                const binary = patch.indexOf(Buffer.from("\nGIT binary patch"));
                const ends = [hunk, binary].filter((n) => n !== -1);
                return ends.length ? Math.min(...ends) + 1 : patch.length;
            })();
            const header = patch.subarray(0, headerEnd).toString("utf8").split(`a/${path}`).join(`a/${to}`).split(`b/${path}`).join(`b/${to}`);
            patch = Buffer.concat([Buffer.from(header, "utf8"), patch.subarray(headerEnd)]);
            path = to;
        }
        return { path, patch };
    });
}

/// Apply the patches in `tree` (a checkout of this repository). Returns the paths that
/// merged cleanly, that have conflict markers, and that couldn't be patched at all.
///
/// A three-way merge needs upstream's version of each file before the change (the blob
/// the patch's `index` line names). This repository only has those for files as they
/// were imported, so the missing ones are copied in from upstream first.
function apply(tree, list, scratch, upstream) {
    const result = { clean: [], conflicted: [], failed: [] };
    const dir = join(scratch, "patches");
    mkdirSync(dir, { recursive: true });
    list.forEach(({ path, patch }, i) => {
        const file = join(dir, `${String(i).padStart(4, "0")}.patch`);
        writeFileSync(file, patch);
        const header = patch.subarray(0, Math.min(patch.length, 4096)).toString("latin1");
        const before = /^index ([0-9a-f]{40})../m.exec(header)?.[1];
        if (before && !/^0+$/.test(before) && git(tree, ["cat-file", "-e", before]).status !== 0) {
            const blob = git(upstream, ["cat-file", "blob", before], { binary: true });
            if (blob.status === 0) must(tree, ["hash-object", "-w", "-t", "blob", "--no-filters", "--stdin"], { input: blob.stdout });
        }
        const run = git(tree, ["apply", "--3way", "--ignore-whitespace", "--whitespace=nowarn", `--directory=${APP}`, file]);
        const said = `${run.stdout}${run.stderr}`;
        if (run.status === 0 && !/with conflicts/.test(said)) {
            result.clean.push(path);
        } else if (/with conflicts/.test(said)) {
            result.conflicted.push(path);
        } else {
            const why = said.split("\n").filter((line) => line.startsWith("error:")).map((line) => line.slice(7)).join("; ");
            result.failed.push({ path, why: why || said.trim(), patch: file });
        }
    });
    return result;
}

/// Why the tree is too dirty to sync into, or null.
function dirty(root) {
    const tracked = must(root, ["status", "--porcelain", "--untracked-files=no"]);
    if (tracked) return `uncommitted changes:\n${tracked}`;
    const untracked = must(root, ["status", "--porcelain", "--untracked-files=all", "--", APP]);
    if (untracked) return `untracked files in ${APP}:\n${untracked}`;
    return null;
}

function record(root, target) {
    const file = join(root, RECORD);
    const text = readFileSync(file, "utf8");
    writeFileSync(file, text.replace(RECORD_LINE, `upstream-commit: ${target}`));
}

function report(result) {
    console.log(`${result.clean.length} file(s) merged cleanly`);
    if (result.conflicted.length) {
        console.log(`${result.conflicted.length} file(s) with conflicts (markers are in the files):`);
        for (const path of result.conflicted) console.log(`  CONFLICT ${APP}/${path}`);
    }
    if (result.failed.length) {
        console.log(`${result.failed.length} file(s) couldn't be patched (Riff removed or replaced them; apply by hand if still wanted):`);
        for (const { path, why } of result.failed) console.log(`  FAILED   ${APP}/${path}: ${why}`);
    }
}

function main(argv) {
    const options = parse(argv);
    if (options.help) {
        console.log(readFileSync(new URL(import.meta.url), "utf8").split("\n").filter((l) => l.startsWith("//")).map((l) => l.slice(3)).join("\n"));
        return 0;
    }
    const root = must(process.cwd(), ["rev-parse", "--show-toplevel"]);
    const from = recorded(root);
    const scratch = mkdtempSync(join(tmpdir(), "riff-sync-"));
    let worktree = null;
    try {
        if (!options.check && !options.dryRun) {
            const why = dirty(root);
            if (why) throw new Failure(`the working tree isn't clean, commit or stash first.\n${why}`);
        }
        const upstream = upstreamClone(options, scratch);
        const { base, target } = range(upstream, from, options.ref);
        const commits = commitsBetween(upstream, base, target);
        console.log(`recorded upstream commit: ${base}`);
        console.log(`upstream is at:           ${target}`);
        if (commits.length === 0) {
            console.log("up to date: upstream has 0 new commits");
            return options.check ? 1 : 0;
        }
        console.log(`upstream has ${commits.length} new commit(s):`);
        for (const line of commits) console.log(`  ${line}`);
        if (options.check) return 0;

        const list = patches(upstream, base, target, renames(root));
        console.log(`${list.length} imported file(s) changed upstream`);
        let tree = root;
        if (options.dryRun) {
            worktree = join(scratch, "worktree");
            must(root, ["worktree", "add", "--quiet", "--detach", worktree, "HEAD"]);
            tree = worktree;
        }
        const result = apply(tree, list, scratch, upstream);
        report(result);
        const ok = result.conflicted.length === 0 && result.failed.length === 0;
        if (options.dryRun) {
            console.log(ok ? "dry run: it would apply cleanly. Nothing was changed." : "dry run: it would not apply cleanly. Nothing was changed.");
            return ok ? 0 : 1;
        }
        if (ok || options.forceRecord) {
            record(root, target);
            console.log(`${RECORD} now records ${target}${ok ? "" : " (forced, with the problems above)"}`);
        } else {
            console.log(`${RECORD} still records ${base}: resolve the files above, then run again with --force-record, or set the line by hand`);
        }
        console.log("Nothing was committed. Build, test, review `git status`, then commit.");
        return ok ? 0 : 1;
    } finally {
        if (worktree) git(root, ["worktree", "remove", "--force", worktree]);
        rmSync(scratch, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
        if (worktree) git(root, ["worktree", "prune"]);
    }
}

try {
    process.exitCode = main(process.argv.slice(2));
} catch (error) {
    if (!(error instanceof Failure)) throw error;
    console.error(`sync-upstream: ${error.message}`);
    process.exitCode = 2;
}
