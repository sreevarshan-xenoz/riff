#!/usr/bin/env node
// Exercises scripts/sync-upstream.mjs end to end, on throwaway repositories in the
// system's temp folder: a made-up "upstream" and a made-up Riff repository that imported
// it. Nothing here touches this repository, the real upstream or the network.
//
//   node scripts/test-sync-upstream.mjs
//
// Exits 0 when every step behaves, 1 with the failed step otherwise.

import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const TOOL = join(dirname(fileURLToPath(import.meta.url)), "sync-upstream.mjs");
const scratch = mkdtempSync(join(tmpdir(), "riff-sync-test-"));
let upstream = "";
let riff = "";
let step = 0;
let mode = "";

function git(cwd, ...args) {
    const identity = ["-c", "user.name=Test", "-c", "user.email=test@example.com", "-c", "commit.gpgsign=false"];
    const result = spawnSync("git", [...identity, ...args], { cwd, encoding: "utf8" });
    if (result.status !== 0) throw new Error(`git ${args.join(" ")} in ${cwd}:\n${result.stderr}`);
    return result.stdout.trim();
}

function write(root, path, text) {
    mkdirSync(dirname(join(root, path)), { recursive: true });
    writeFileSync(join(root, path), text);
}

const read = (root, path) => readFileSync(join(root, path), "utf8").replace(/\r\n/g, "\n");

/// Run the tool in the made-up Riff repository.
function sync(...args) {
    const result = spawnSync(process.execPath, [TOOL, "--upstream", upstream, ...args], { cwd: riff, encoding: "utf8" });
    return { status: result.status, out: `${result.stdout}${result.stderr}` };
}

function check(what, ok, detail = "") {
    step += 1;
    if (!ok) {
        console.error(`FAIL ${step}. [${mode}] ${what}\n${detail}`);
        throw new Error("failed");
    }
    console.log(`ok ${step}. [${mode}] ${what}`);
}

const lines = (n, change = {}) => Array.from({ length: n }, (_, i) => change[i + 1] ?? `line ${i + 1}`).join("\n") + "\n";

/// The whole exercise, in repositories whose line-ending setting is `autocrlf`: Windows
/// checkouts usually have it on, Linux ones off, and the merge has to work with both.
function scenario(autocrlf) {
    mode = `autocrlf=${autocrlf}`;
    upstream = join(scratch, `upstream-${autocrlf}`);
    riff = join(scratch, `riff-${autocrlf}`);
    // Upstream, as it was when Riff imported it.
    mkdirSync(upstream);
    git(upstream, "init", "--quiet", "--initial-branch=main");
    git(upstream, "config", "core.autocrlf", autocrlf);
    write(upstream, "src/a.rs", lines(20));
    write(upstream, "src/b.rs", lines(40));
    write(upstream, "src/gone.rs", lines(5));
    write(upstream, "linux/ytm-rs.desktop", "[Desktop Entry]\nName=ytm-rs\nExec=ytm-rs\nTerminal=false\nType=Application\nCategories=Audio;\n");
    write(upstream, "Cargo.toml", '[package]\nname = "ytm-rs"\n');
    write(upstream, "LICENSE", "GPL\n");
    write(upstream, "README.md", "upstream's readme\n");
    write(upstream, "site/index.html", "<p>upstream's site</p>\n");
    git(upstream, "add", "-A");
    git(upstream, "commit", "--quiet", "-m", "the commit Riff imported");
    const c1 = git(upstream, "rev-parse", "HEAD");

    // Riff: the import, then its own changes (an edit, a rename, a removed file).
    mkdirSync(riff);
    git(riff, "init", "--quiet", "--initial-branch=main");
    git(riff, "config", "core.autocrlf", autocrlf);
    for (const path of ["src/a.rs", "src/b.rs", "src/gone.rs", "linux/ytm-rs.desktop", "Cargo.toml", "LICENSE"]) {
        write(riff, `apps/riff/${path}`, readFileSync(join(upstream, path), "utf8"));
    }
    write(riff, "apps/riff/UPSTREAM.md", `# Upstream\n\nImported from ytm-rs.\n\nupstream-commit: ${c1}\n\nMore text.\n`);
    write(riff, "README.md", "Riff's own readme\n");
    git(riff, "add", "-A");
    git(riff, "commit", "--quiet", "-m", "import");
    write(riff, "apps/riff/src/b.rs", lines(40, { 5: "line 5, as Riff has it" }));
    renameSync(join(riff, "apps/riff/linux/ytm-rs.desktop"), join(riff, "apps/riff/linux/dev.riff.Riff.desktop"));
    write(riff, "apps/riff/linux/dev.riff.Riff.desktop", "[Desktop Entry]\nName=Riff\nExec=riff\nTerminal=false\nType=Application\nCategories=Audio;\n");
    rmSync(join(riff, "apps/riff/src/gone.rs"));
    git(riff, "add", "-A");
    git(riff, "commit", "--quiet", "-m", "Riff's changes");

    let run = sync("--check");
    check("--check says up to date when upstream hasn't moved (exit 1)", run.status === 1 && /up to date: upstream has 0 new commits/.test(run.out), run.out);

    // Upstream moves on: a fix in a.rs, one in b.rs away from Riff's edit, one in the
    // file Riff renamed, a new file, and things Riff never imported.
    write(upstream, "src/a.rs", lines(20, { 10: "line 10, fixed upstream" }));
    write(upstream, "src/b.rs", lines(40, { 30: "line 30, fixed upstream" }));
    write(upstream, "src/new.rs", "// new upstream\n");
    write(upstream, "linux/ytm-rs.desktop", "[Desktop Entry]\nName=ytm-rs\nExec=ytm-rs\nTerminal=false\nType=Application\nCategories=Audio;Music;\n");
    write(upstream, "README.md", "upstream's readme, changed\n");
    write(upstream, "site/index.html", "<p>changed</p>\n");
    git(upstream, "add", "-A");
    git(upstream, "commit", "--quiet", "-m", "Fix the YouTube thing");
    const c2 = git(upstream, "rev-parse", "HEAD");

    run = sync("--check");
    check("--check lists the new commit (exit 0)", run.status === 0 && /upstream has 1 new commit/.test(run.out) && /Fix the YouTube thing/.test(run.out), run.out);
    check("--check changed nothing", git(riff, "status", "--porcelain") === "");

    const head = git(riff, "rev-parse", "HEAD");
    run = sync("--dry-run");
    check("--dry-run says it would apply cleanly (exit 0)", run.status === 0 && /would apply cleanly/.test(run.out) && /4 file\(s\) merged cleanly/.test(run.out), run.out);
    check(
        "--dry-run changed nothing and left no worktree behind",
        git(riff, "status", "--porcelain") === "" && read(riff, "apps/riff/UPSTREAM.md").includes(c1) && git(riff, "worktree", "list").split("\n").length === 1,
        git(riff, "worktree", "list"),
    );

    // A dirty tree is refused.
    write(riff, "README.md", "edited\n");
    run = sync();
    check("a dirty tree is refused (exit 2), nothing applied", run.status === 2 && /isn't clean/.test(run.out) && read(riff, "apps/riff/src/a.rs") === lines(20), run.out);
    git(riff, "checkout", "--", "README.md");
    write(riff, "apps/riff/src/stray.rs", "// untracked\n");
    run = sync();
    check("an untracked file in the app is refused (exit 2)", run.status === 2 && /untracked files/.test(run.out), run.out);
    rmSync(join(riff, "apps/riff/src/stray.rs"));

    run = sync();
    check("the sync applies cleanly (exit 0)", run.status === 0 && /4 file\(s\) merged cleanly/.test(run.out), run.out);
    check("upstream's change landed in apps/riff/src", read(riff, "apps/riff/src/a.rs") === lines(20, { 10: "line 10, fixed upstream" }));
    check("a file Riff also changed has both changes", read(riff, "apps/riff/src/b.rs") === lines(40, { 5: "line 5, as Riff has it", 30: "line 30, fixed upstream" }), read(riff, "apps/riff/src/b.rs"));
    check("a new upstream file arrived", read(riff, "apps/riff/src/new.rs") === "// new upstream\n");
    check(
        "a change to a file Riff renamed went to the new name",
        read(riff, "apps/riff/linux/dev.riff.Riff.desktop") === "[Desktop Entry]\nName=Riff\nExec=riff\nTerminal=false\nType=Application\nCategories=Audio;Music;\n" &&
            !existsSync(join(riff, "apps/riff/linux/ytm-rs.desktop")),
        read(riff, "apps/riff/linux/dev.riff.Riff.desktop"),
    );
    check("what Riff never imported stayed out", !existsSync(join(riff, "apps/riff/README.md")) && !existsSync(join(riff, "apps/riff/site")) && read(riff, "README.md") === "Riff's own readme\n");
    check("UPSTREAM.md records the new commit, the rest of it untouched", read(riff, "apps/riff/UPSTREAM.md") === `# Upstream\n\nImported from ytm-rs.\n\nupstream-commit: ${c2}\n\nMore text.\n`, read(riff, "apps/riff/UPSTREAM.md"));
    check("nothing was committed", git(riff, "rev-parse", "HEAD") === head && git(riff, "status", "--porcelain") !== "");
    git(riff, "add", "-A");
    git(riff, "commit", "--quiet", "-m", "sync upstream");
    // As in a later clone: only what the commits hold, none of the objects the merge
    // left lying around. The next sync must still find upstream's side of each file.
    git(riff, "gc", "--quiet", "--prune=now");

    run = sync("--check");
    check("after the sync, --check is up to date again (exit 1)", run.status === 1, run.out);

    // Upstream changes the line Riff changed, a file Riff removed, and one clean file.
    write(upstream, "src/b.rs", lines(40, { 5: "line 5, as upstream now has it", 30: "line 30, fixed upstream" }));
    write(upstream, "src/gone.rs", lines(5, { 2: "line 2, changed upstream" }));
    write(upstream, "src/a.rs", lines(20, { 10: "line 10, fixed upstream", 15: "line 15, fixed upstream" }));
    git(upstream, "add", "-A");
    git(upstream, "commit", "--quiet", "-m", "Change what Riff changed");
    const c3 = git(upstream, "rev-parse", "HEAD");

    run = sync("--dry-run");
    check("--dry-run reports the conflict (exit 1) and changes nothing", run.status === 1 && /CONFLICT apps\/riff\/src\/b\.rs/.test(run.out) && git(riff, "status", "--porcelain") === "", run.out);

    run = sync();
    check(
        "a conflict is reported (exit 1), with the file Riff removed",
        run.status === 1 && /CONFLICT apps\/riff\/src\/b\.rs/.test(run.out) && /FAILED {3}apps\/riff\/src\/gone\.rs/.test(run.out) && /1 file\(s\) merged cleanly/.test(run.out),
        run.out,
    );
    check("the conflict is marked in the file", /^<<<<<<< /m.test(read(riff, "apps/riff/src/b.rs")) && read(riff, "apps/riff/src/b.rs").includes("line 5, as Riff has it"));
    check("the clean file still merged", read(riff, "apps/riff/src/a.rs").includes("line 15, fixed upstream"));
    check("the recorded commit did not move", read(riff, "apps/riff/UPSTREAM.md").includes(`upstream-commit: ${c2}\n`), read(riff, "apps/riff/UPSTREAM.md"));

    git(riff, "reset", "--quiet", "--hard", "HEAD");
    run = sync("--force-record");
    check("--force-record records the commit despite the conflict (exit 1)", run.status === 1 && read(riff, "apps/riff/UPSTREAM.md").includes(`upstream-commit: ${c3}\n`), run.out);
    git(riff, "reset", "--quiet", "--hard", "HEAD");

    // A clone too shallow to hold the recorded commit.
    write(riff, "apps/riff/UPSTREAM.md", "upstream-commit: 0123456789abcdef0123456789abcdef01234567\n");
    git(riff, "commit", "--quiet", "-am", "a commit upstream doesn't have");
    run = sync("--check");
    check("a recorded commit upstream doesn't have is an error (exit 2)", run.status === 2 && /isn't in/.test(run.out), run.out);
    write(riff, "apps/riff/UPSTREAM.md", "no line here\n");
    git(riff, "commit", "--quiet", "-am", "no record");
    run = sync("--check");
    check("a missing upstream-commit line is an error (exit 2)", run.status === 2 && /no "upstream-commit: <sha>" line/.test(run.out), run.out);
}

try {
    scenario("false");
    scenario("true");
    console.log(`\nall ${step} checks passed`);
} catch (error) {
    if (error.message !== "failed") console.error(error);
    process.exitCode = 1;
} finally {
    rmSync(scratch, { recursive: true, force: true, maxRetries: 5, retryDelay: 200 });
}
