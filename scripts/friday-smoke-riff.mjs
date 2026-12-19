// Checks the control API of a running Riff (docs/FRIDAY.md, "Riff app"): connects to its
// pipe or socket and looks at the shape of what it answers. Node.js, no dependencies.
//
//   node scripts/friday-smoke-riff.mjs [--pipe <name> | --socket <path>] [--play <query>]
//
// The endpoint is --pipe / --socket, else RIFF_PIPE / RIFF_SOCKET, else the default
// (\\.\pipe\riff on Windows, $XDG_RUNTIME_DIR/riff/riff.sock elsewhere).
//
// Without --play it only reads: nothing is searched for, started, paused or changed (the
// volume is set to what it already is). With --play <query> it searches YouTube Music for
// the query, plays the first result, waits for it to be what is playing, and pauses it.

import assert from 'node:assert/strict';
import { once } from 'node:events';
import net from 'node:net';
import { join } from 'node:path';
import { createInterface } from 'node:readline';
import { setTimeout as delay } from 'node:timers/promises';

const windows = process.platform === 'win32';
const args = process.argv.slice(2);

function option(name) {
  const at = args.indexOf(name);
  if (at === -1) return undefined;
  assert(args[at + 1], name + ' needs a value');
  return args[at + 1];
}

function endpoint() {
  if (windows) {
    const name = option('--pipe') ?? process.env.RIFF_PIPE ?? 'riff';
    return name.startsWith('\\\\') ? name : '\\\\.\\pipe\\' + name;
  }
  const given = option('--socket') ?? process.env.RIFF_SOCKET;
  if (given) return given;
  const runtime = process.env.XDG_RUNTIME_DIR;
  return runtime ? join(runtime, 'riff', 'riff.sock') : '/tmp/riff-' + process.getuid() + '.sock';
}

const states = ['stopped', 'playing', 'paused'];
const isText = (value) => typeof value === 'string';
const textOrNull = (value) => value === null || isText(value);
const isCount = (value) => Number.isInteger(value) && value >= 0;

function checkNowPlaying(reply, from) {
  assert(states.includes(reply.state), from + ': state ' + JSON.stringify(reply.state));
  for (const field of ['title', 'artist', 'album', 'source']) {
    assert(field in reply && textOrNull(reply[field]), from + ': ' + field);
  }
  assert(isCount(reply.position_ms), from + ': position_ms');
  assert('duration_ms' in reply && (reply.duration_ms === null || isCount(reply.duration_ms)), from + ': duration_ms');
  assert(!('lyric_line' in reply) || isText(reply.lyric_line), from + ': lyric_line');
  if (reply.state === 'stopped' && reply.title === null) assert.equal(reply.source, null, from + ': source with no track');
}

function checkTrack(track, from) {
  assert(isText(track.id) && track.id.includes(':'), from + ': id');
  assert(isText(track.title), from + ': title');
  assert(textOrNull(track.artist) && textOrNull(track.album), from + ': artist, album');
  assert(track.duration_ms === null || isCount(track.duration_ms), from + ': duration_ms');
  assert(isText(track.source) && track.id.startsWith(track.source + ':'), from + ': source');
}

// Nothing a reply says may be the account, a cookie or a token.
function checkNoSecrets(line) {
  for (const word of ['SAPISID', '__Secure-', 'access_token', 'refresh_token', 'ya29.']) {
    assert(!line.includes(word), 'a reply mentions ' + word);
  }
}

const path = endpoint();
const connection = net.createConnection(path);
try {
  try {
    await once(connection, 'connect');
  } catch (error) {
    throw new Error('Riff is not listening on ' + path + ' (' + error.code + '). Is the app running?');
  }
  connection.setTimeout(20000, () => connection.destroy(new Error('no reply within 20 s')));
  const lines = createInterface({ input: connection, crlfDelay: Infinity })[Symbol.asyncIterator]();

  async function raw(line) {
    connection.write(line + '\n');
    const { value } = await lines.next();
    assert(value, 'Riff hung up before replying');
    checkNoSecrets(value);
    const reply = JSON.parse(value);
    assert.equal(typeof reply.ok, 'boolean', 'every reply has ok: ' + value);
    return reply;
  }

  async function send(request) {
    const reply = await raw(JSON.stringify(request));
    assert.equal(reply.ok, true, JSON.stringify(request) + ' -> ' + JSON.stringify(reply));
    return reply;
  }

  async function refused(line, code) {
    const reply = await raw(line);
    assert.equal(reply.ok, false, line + ' -> ' + JSON.stringify(reply));
    assert.equal(reply.error?.code, code, line + ' -> ' + JSON.stringify(reply));
    assert(isText(reply.error.message) && reply.error.message.length > 0, 'error.message');
  }

  const now = await send({ cmd: 'now-playing' });
  checkNowPlaying(now, 'now-playing');

  const { sources } = await send({ cmd: 'sources' });
  assert(Array.isArray(sources) && sources.length > 0, 'sources');
  for (const source of sources) {
    assert(isText(source.name) && typeof source.enabled === 'boolean', 'sources: name, enabled');
    assert(!('reason' in source) || isText(source.reason), 'sources: reason');
  }
  assert(sources.some((source) => source.name === 'youtube-music'), 'sources lists youtube-music');
  // A source that isn't ready says why: it is not an error, and not left unexplained.
  for (const source of sources.filter((source) => !source.enabled)) {
    assert(isText(source.reason), `sources: ${source.name} is off without a reason`);
  }

  const queue = await send({ cmd: 'queue' });
  assert(Array.isArray(queue.entries), 'queue: entries');
  assert(['off', 'one', 'all'].includes(queue.repeat) && typeof queue.shuffle === 'boolean', 'queue: repeat, shuffle');
  for (const entry of queue.entries) {
    assert(Number.isInteger(entry.id) && isText(entry.track_id), 'queue: id, track_id');
    if (entry.track !== null) checkTrack(entry.track, 'queue track');
  }

  const { volume } = await send({ cmd: 'volume' });
  assert(typeof volume === 'number' && volume >= 0 && volume <= 1, 'volume: ' + volume);
  // Set to what it is: the command is tried, and nothing changes.
  assert.equal((await send({ cmd: 'volume', volume })).volume, volume);

  const { lines: lyrics } = await send({ cmd: 'lyrics' });
  assert(Array.isArray(lyrics), 'lyrics: lines');
  for (const line of lyrics) assert(isCount(line.time_ms) && isText(line.text), 'lyrics: time_ms, text');

  await refused(JSON.stringify({ cmd: 'no-such-command' }), 'unknown_command');
  await refused(JSON.stringify({ cmd: 'library-scan', path: '.' }), 'unknown_command');
  await refused('this is not json', 'invalid_request');
  await refused(JSON.stringify({ cmd: 'seek' }), 'invalid_request');
  await refused(JSON.stringify({ cmd: 'volume', volume: 2 }), 'invalid_request');
  await refused(JSON.stringify({ cmd: 'play', path: 'nothing.mp3' }), 'invalid_target');
  await refused(JSON.stringify({ cmd: 'search', query: 'x', source: 'no-such-source' }), 'unknown_source');
  // None of that changed what is playing.
  const after = await send({ cmd: 'now-playing' });
  assert.equal(after.state, now.state);
  assert.equal(after.title, now.title);

  const summary = now.state + (now.title ? ' "' + now.title + '"' : '') + ', ' + queue.entries.length + ' queued, volume ' + volume
    + ', sources ' + sources.map((source) => source.name + (source.enabled ? '' : ' (off)')).join(', ');

  const query = option('--play');
  if (query !== undefined) {
    const { results } = await send({ cmd: 'search', query, limit: 3 });
    assert(Array.isArray(results) && results.length > 0, 'search found nothing for ' + query);
    assert(results.length <= 3, 'search: limit');
    for (const track of results) checkTrack(track, 'search result');
    const playing = await send({ cmd: 'play', track_id: results[0].id });
    checkNowPlaying(playing, 'play');
    assert.equal(playing.state, 'playing');
    const deadline = Date.now() + 20000;
    let current;
    do {
      await delay(250);
      current = await send({ cmd: 'now-playing' });
      checkNowPlaying(current, 'now-playing');
    } while (!(current.title === results[0].title && current.position_ms > 0) && Date.now() < deadline);
    assert.equal(current.title, results[0].title, 'the first result is what plays');
    assert(current.position_ms > 0, 'playback did not start within 20 s');
    const paused = await send({ cmd: 'pause' });
    assert.equal(paused.state, 'paused');
    console.log('Riff control smoke passed with playback of "' + results[0].title + '" (' + summary + ')');
  } else {
    console.log('Riff control smoke passed (' + summary + ')');
  }
} finally {
  connection.destroy();
}
