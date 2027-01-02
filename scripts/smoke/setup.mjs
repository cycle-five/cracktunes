// Fills an empty Microcord: two servers, one person, the bot, and the ear.
// setup.mjs <out.json>. Every account and token is throwaway.
import fs from 'node:fs';
const API = 'http://127.0.0.1:8080/api/v10';
async function call(method, path, token, body) {
  const headers = { 'content-type': 'application/json', ...(token && { authorization: token }) };
  const r = await fetch(API + path, { method, headers, body: body && JSON.stringify(body) });
  const text = await r.text();
  if (!r.ok) throw new Error(`${method} ${path}: ${r.status} ${text.slice(0, 300)}`);
  return text ? JSON.parse(text) : null;
}
const { token } = await call('POST', '/auth/register', null, {
  username: 'tester', email: 'tester@example.com', password: crypto.randomUUID(), date_of_birth: '1999-01-01', consent: true,
});
async function server(name) {
  const { id } = await call('POST', '/guilds', token, { name });
  const rooms = await call('GET', `/guilds/${id}/channels`, token);
  const voice = rooms.find(c => c.type === 2) ?? (await call('POST', `/guilds/${id}/channels`, token, { name: 'Music', type: 2 }));
  return { id, text: rooms.find(c => c.type === 0).id, voice: voice.id };
}
const a = await server('Smoke A'), b = await server('Smoke B');
async function bot(name, servers, permissions, flags) {
  const { id } = await call('POST', '/applications', token, { name });
  const made = await call('POST', `/applications/${id}/bot`, token, {});
  if (flags) await call('PATCH', `/applications/${id}`, token, { flags });
  for (const s of servers) await call('POST', `/oauth2/authorize?client_id=${id}&scope=bot%20applications.commands&permissions=${permissions}`, token, { guild_id: s.id, permissions, authorize: true });
  return made.token;
}
// The flags are the privileged intents: presences, members, message content.
const cracktunes = await bot('CrackTunes', [a, b], '8', (1 << 13) | (1 << 15) | (1 << 19));
const ear = await bot('Ear', [a], '3146752');
fs.writeFileSync(process.argv[2], JSON.stringify({ token, a, b, bot: cracktunes, ear }), { mode: 0o600 });
