export interface Env {
  PROXY_SECRET: string;
}

async function safeEqual(a: string, b: string): Promise<boolean> {
  const enc = new TextEncoder();
  const [ha, hb] = await Promise.all([
    crypto.subtle.digest('SHA-256', enc.encode(a)),
    crypto.subtle.digest('SHA-256', enc.encode(b)),
  ]);
  return crypto.subtle.timingSafeEqual(ha, hb);
}

export default {
  async fetch(req: Request, env: Env): Promise<Response> {
    const url = new URL(req.url);
    const parts = url.pathname.split('/').filter(Boolean);
    const seg = parts[0] === 'file' ? parts[1] : parts[0];
    const hasBotPrefix = Boolean(seg && seg.startsWith('bot') && seg.includes(':'));

    const ok =
      hasBotPrefix &&
      (req.method === 'GET' || req.method === 'POST') &&
      Boolean(env.PROXY_SECRET) &&
      (await safeEqual(req.headers.get('X-DG-Secret') || '', env.PROXY_SECRET));

    if (!ok) {
      return new Response('forbidden', { status: 403 });
    }

    const headers = new Headers(req.headers);
    headers.delete('X-DG-Secret');
    headers.delete('host');

    return fetch('https://api.telegram.org' + url.pathname + url.search, {
      method: req.method,
      headers,
      body: req.method === 'GET' ? undefined : req.body,
    });
  },
};
