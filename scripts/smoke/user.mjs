// The person in the smoke test: runs the commands below and writes down what the
// bot answers. user.mjs <setup.json> <fixtures dir> <out.jsonl>
import fs from 'node:fs';
import path from 'node:path';
const [setup, fixtures, out] = process.argv.slice(2);
const me = JSON.parse(fs.readFileSync(setup));
const API = 'http://127.0.0.1:8080/api/v10', headers = { authorization: me.token };
const YOUTUBE = 'https://www.youtube.com/watch?v=cqNqNtdA_Fg', SOUNDCLOUD = 'https://soundcloud.com/cyclefive/chess-ezra-pound';
const wait = seconds => new Promise(done => setTimeout(done, seconds * 1000));

const log = [];
function note(entry) {
  log.push({ at: Date.now(), ...entry });
  fs.appendFileSync(out, JSON.stringify(log.at(-1)) + '\n');
  const { kind, where = '', text = '' } = entry;
  console.log(`${((log.at(-1).at - log[0].at) / 1000).toFixed(1).padStart(6)} ${kind.padEnd(7)} ${where} ${text.slice(0, 150)}`);
}
const textOf = m => [
  m.content,
  ...(m.embeds ?? []).flatMap(e => [e.author?.name, e.title, e.description, ...(e.fields ?? []).map(f => `${f.name}: ${f.value}`), e.footer?.text]),
  ...(m.components ?? []).flatMap(row => (row.components ?? []).map(b => `[${b.emoji?.name ?? b.label}]`)),
].filter(Boolean).join(' | ').replaceAll('\n', ' / ');

let session;
const gateway = new WebSocket('ws://127.0.0.1:8081/?v=10&encoding=json');
gateway.onmessage = ({ data }) => {
  const { op, t, s, d } = JSON.parse(data);
  if (op === 10) {
    gateway.send(JSON.stringify({ op: 2, d: { token: me.token, capabilities: 0, properties: { os: 'linux', browser: 'smoke', device: 'smoke' } } }));
    setInterval(() => gateway.send(JSON.stringify({ op: 1, d: s ?? null })), 30000);
  }
  if (t === 'READY') session = d.session_id;
  const where = d?.guild_id === me.b.id ? 'B' : 'A';
  if (t === 'MESSAGE_CREATE' && d.author?.bot) note({ kind: 'says', where, text: textOf(d) || '(thinking)' });
  if (t === 'MESSAGE_UPDATE' && d.author?.bot) note({ kind: 'edits', where, text: textOf(d) });
  if (t === 'INTERACTION_FAILURE') note({ kind: 'failed', text: 'the command got no answer' });
};
while (!session) await wait(0.1);

const index = await (await fetch(`${API}/guilds/${me.a.id}/application-command-index`, { headers })).json();
const commands = Object.fromEntries(index.application_commands.map(c => [c.name, c]));
let since = 0;
/** Run a slash command. `file` is a fixture's name; `server` is `me.a` or `me.b`. */
async function run(name, options = {}, { file, server = me.a } = {}) {
  const command = commands[name];
  if (!command) return note({ kind: 'failed', text: `there is no /${name}` });
  since = log.length;
  note({ kind: 'command', where: server === me.b ? 'B' : 'A', text: `/${name} ${Object.entries(options).map(([k, v]) => `${k}=${v}`).join(' ')}${file ?? ''}` });
  const given = Object.entries(options).map(([name, value]) => ({ name, value, type: command.options.find(o => o.name === name).type }));
  if (file) given.push({ name: 'file', value: '0', type: 11 });
  const body = new FormData();
  body.append('payload_json', JSON.stringify({
    type: 2, application_id: command.application_id, guild_id: server.id, channel_id: server.text, session_id: session, nonce: String(Date.now()),
    data: { version: command.version, id: command.id, name, type: 1, options: given, attachments: file ? [{ id: '0', filename: file }] : [] },
  }));
  if (file) body.append('files[0]', new Blob([fs.readFileSync(path.join(fixtures, file))]), file);
  const r = await fetch(`${API}/interactions`, { method: 'POST', headers, body });
  if (!r.ok) note({ kind: 'failed', text: `${r.status} ${(await r.text()).slice(0, 200)}` });
}
/** Wait for the bot to say something like `pattern` since the last command. */
async function until(pattern, seconds = 40) {
  for (const end = Date.now() + seconds * 1000; Date.now() < end; await wait(0.05)) {
    if (log.slice(since).some(e => ['says', 'edits'].includes(e.kind) && pattern.test(e.text))) return;
  }
  note({ kind: 'failed', text: `the bot never said ${pattern}` });
}
/** Let it play, and name what the ear hears meanwhile. */
async function listen(what, seconds) {
  const from = Date.now();
  await wait(seconds);
  note({ kind: 'heard', text: what, from });
}
function join(server) {
  gateway.send(JSON.stringify({ op: 4, d: { guild_id: server.id, channel_id: server.voice, self_mute: false, self_deaf: false } }));
  note({ kind: 'moves', where: server === me.b ? 'B' : 'A', text: 'joins the voice channel' });
  return wait(2);
}

// The session.
await run('ping'); await until(/Pong!/);
await join(me.a);

await run('play', { query: YOUTUBE }); await until(/Now playing/);
await listen('YouTube', 12);
await run('volume', { level: 50 }); await until(/50%/); await listen('YouTube at half volume', 7);
await run('volume', { level: 100 }); await until(/100%/); await listen('YouTube at full volume', 5);
await run('seek', { seek_time: '1:30' }); await listen('YouTube from 1:30', 8);
await run('seek', { seek_time: '0:20' }); await listen('YouTube back at 0:20', 8);
await run('pause'); await listen('YouTube paused', 4);
await run('resume'); await listen('YouTube resumed', 5);

await run('play', { query: SOUNDCLOUD }); await until(/Added to queue/);
await run('queue'); await until(/Up next/);
await run('skip'); await until(/Chess/); await listen('SoundCloud', 12);
await run('seek', { seek_time: '0:40' }); await listen('SoundCloud from 0:40', 7);
await run('seek', { seek_time: '0:05' }); await listen('SoundCloud back at 0:05', 7);

await run('playfile', {}, { file: 'short.mp3' }); await until(/Added to queue/);
await run('playfile', {}, { file: 'song.mp4' }); await until(/Added to queue/);
await run('skip'); await listen('MP3, then MP4 when it ends', 24);
await run('seek', { seek_time: '0:05' }); await listen('MP4 back at 0:05', 7);

await run('play', { query: 'https://suno.com/song/00000000-0000-0000-0000-000000000000' }); await until(/Suno/i);
await run('play', { query: YOUTUBE }); await until(/Added to queue/);
await run('play', { query: SOUNDCLOUD }); await until(/Added to queue/);
await run('skip'); await listen('YouTube again', 12);

// Take the queue to the other server. The ear stays behind.
await join(me.b);
await run('play', {}, { server: me.b }); await listen('What is left behind in A', 12);
await run('queue', {}, { server: me.b }); await wait(2);
await run('queue'); await wait(2);
await run('stop', {}, { server: me.b }); await wait(2);
await join(me.a);
await run('stop'); await wait(2);
await run('leave'); await wait(2);
process.exit();
