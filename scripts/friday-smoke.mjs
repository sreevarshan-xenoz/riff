import assert from 'node:assert/strict';
import { execFileSync, spawn } from 'node:child_process';
import { once } from 'node:events';
import { mkdir, mkdtemp, rm, writeFile } from 'node:fs/promises';
import net from 'node:net';
import { tmpdir } from 'node:os';
import { join, resolve } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';

const windows = process.platform === 'win32';
const defaultDaemon = join('target', 'debug', windows ? 'riff-daemon.exe' : 'riff-daemon');
const args = process.argv.slice(2);
const checkMpris = args.includes('--mpris');
const daemon = resolve(args.find((arg) => arg !== '--mpris') ?? defaultDaemon);
const busName = 'org.mpris.MediaPlayer2.riff';
const playerInterface = 'org.mpris.MediaPlayer2.Player';
assert(!checkMpris || process.platform === 'linux', '--mpris requires a Linux session bus');

function chunk(name, data) {
  const header = Buffer.alloc(8);
  header.write(name, 'ascii');
  header.writeUInt32LE(data.length, 4);
  const padding = Buffer.alloc(data.length % 2);
  return Buffer.concat([header, data, padding]);
}

function fixture(title, artist) {
  const format = Buffer.alloc(16);
  format.writeUInt16LE(1, 0);
  format.writeUInt16LE(1, 2);
  format.writeUInt32LE(8000, 4);
  format.writeUInt32LE(16000, 8);
  format.writeUInt16LE(2, 12);
  format.writeUInt16LE(16, 14);
  const info = Buffer.concat([
    Buffer.from('INFO'),
    chunk('INAM', Buffer.from(title + '\0')),
    chunk('IART', Buffer.from(artist + '\0')),
  ]);
  return chunk('RIFF', Buffer.concat([
    Buffer.from('WAVE'),
    chunk('fmt ', format),
    chunk('LIST', info),
    chunk('data', Buffer.alloc(16000 * 30)),
  ]));
}

async function waitFor(description, probe) {
  const deadline = Date.now() + 8000;
  do {
    const result = await probe();
    if (result) return result;
    await delay(50);
  } while (Date.now() < deadline);
  throw new Error('Timed out waiting for ' + description);
}

function gdbus(method, params = []) {
  return execFileSync('gdbus', [
    'call', '--session', '--dest', busName, '--object-path', '/org/mpris/MediaPlayer2',
    '--method', method, ...params,
  ], { encoding: 'utf8', timeout: 1500, stdio: ['ignore', 'pipe', 'pipe'] });
}

async function expectDesktopStatus(status) {
  await waitFor('MPRIS status ' + status, () => {
    try {
      return gdbus('org.freedesktop.DBus.Properties.Get', [playerInterface, 'PlaybackStatus'])
        .includes("'" + status + "'");
    } catch (error) {
      if (error.code === 'ENOENT') throw error;
      return false;
    }
  });
}

const temp = await mkdtemp(join(tmpdir(), 'riff-friday-'));
let child;
let childExited;
let connection;
try {
  const music = join(temp, 'music');
  await mkdir(music);
  await writeFile(join(music, 'request.wav'), fixture('FRIDAY Request', 'Smoke Test Artist'));
  await writeFile(join(music, 'next.wav'), fixture('Next Track', 'Queue Artist'));
  const endpoint = windows ? String.raw`\\.\pipe\riff-friday-${process.pid}` : join(temp, 'riff.sock');
  const env = { ...process.env, RIFF_DB: join(temp, 'riff.sqlite3'), RIFF_ONLINE_LYRICS: '0',
    RIFF_PODCAST_ENABLED: '0', RIFF_MPRIS_ENABLED: checkMpris ? '1' : '0' };
  delete env.RIFF_LISTENBRAINZ_TOKEN;
  delete env.RIFF_LISTENBRAINZ_TOKEN_FILE;
  delete env.RIFF_SERVER_CONFIG;
  child = spawn(daemon, ['--headless', windows ? '--pipe' : '--socket', endpoint], {
    env, stdio: ['ignore', 'ignore', 'inherit'], windowsHide: true,
  });
  childExited = new Promise((done) => {
    child.once('error', done);
    child.once('close', done);
  });
  await once(child, 'spawn');
  connection = await waitFor('daemon IPC', async () => {
    if (child.exitCode !== null) throw new Error('Daemon exited with code ' + child.exitCode);
    const candidate = net.createConnection(endpoint);
    try {
      await once(candidate, 'connect');
      return candidate;
    } catch (error) {
      candidate.destroy();
      if (!['ENOENT', 'ECONNREFUSED', 'EBUSY'].includes(error.code)) throw error;
      return false;
    }
  });
  connection.setTimeout(10000, () => connection.destroy());
  const lines = createInterface({ input: connection, crlfDelay: Infinity })[Symbol.asyncIterator]();
  async function send(request) {
    connection.write(JSON.stringify(request) + '\n');
    const { value } = await lines.next();
    assert(value, 'daemon disconnected before replying');
    const reply = JSON.parse(value);
    assert.equal(reply.ok, true, JSON.stringify(reply));
    return reply;
  }

  await send({ cmd: 'library-scan', path: music });
  const search = await send({ cmd: 'search', source: 'local', query: 'Smoke Test Artist' });
  assert.equal(search.results[0]?.artist, 'Smoke Test Artist');
  const play = await send({ cmd: 'play', track_id: search.results[0].id });
  assert.equal(play.title, 'FRIDAY Request');
  assert.equal(play.state, 'playing');
  assert.equal((await send({ cmd: 'now-playing' })).title, play.title);

  if (checkMpris) {
    await expectDesktopStatus('Playing');
    gdbus(playerInterface + '.Pause');
    await waitFor('IPC to pause', async () => (await send({ cmd: 'now-playing' })).state === 'paused');
    await expectDesktopStatus('Paused');
    gdbus(playerInterface + '.Play');
    await expectDesktopStatus('Playing');
    const next = await send({ cmd: 'search', source: 'local', query: 'Queue Artist' });
    await send({ cmd: 'queue', action: 'add', track_id: next.results[0].id });
    gdbus(playerInterface + '.Next');
    await waitFor('MPRIS Next', async () => (await send({ cmd: 'now-playing' })).title === 'Next Track');
  }
  console.log('FRIDAY search and playback smoke passed' + (checkMpris ? ' with MPRIS controls' : ''));
} finally {
  connection?.destroy();
  if (child?.pid && child.exitCode === null && child.signalCode === null) child.kill();
  await childExited;
  await rm(temp, { recursive: true, force: true });
}
