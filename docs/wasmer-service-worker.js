/*
 * The HTTP ingress of @wasmer/sdk (copied from @wasmer/sdk/dist/service-worker.js), with these
 * changes for Laravel Rust apps (laravel-rust-browser):
 *
 * - It shares the origin of the website. Only the app's iframe (the one nested document) and the
 *   requests it makes go to the guest; every other page and request goes to the network.
 * - The page that runs the app gets the cross-origin isolation headers, which static hosts such
 *   as GitHub Pages can't send.
 * - No X-Frame-Options on the app's responses: the page shows the app in an iframe.
 * - A new server replaces the old one, so a reload works.
 * - Requests to other origins, such as Google Fonts, go to the network.
 * - X-Forwarded-Host and X-Forwarded-Proto, as a reverse proxy sends them: the guest sees
 *   `Host: localhost`, and builds its URLs from these instead.
 * - Sec-Fetch-Site. The browser doesn't show this header to a service worker either, so the
 *   worker derives it from the referrer. Laravel's CSRF check trusts same-origin requests by it.
 * - A cookie jar. A service worker never sees the browser's Cookie header, and the browser ignores
 *   Set-Cookie on a response that a service worker builds. So this worker keeps the guest's cookies
 *   itself (in Cache Storage, which survives the worker being stopped) and sends them with each
 *   request. Without it, Laravel's session, and with it the CSRF check and login, would not work.
 */
const COOKIE_CACHE = 'laravel-rust-browser-cookies';
// The host document of the SDK. The SDK asks for /.wasmer/host.html; vite.config.js changes that,
// because GitHub Pages doesn't deploy a folder whose name starts with a dot.
const HOST_PATH = '/wasmer-host/';
const COOKIE_KEY = '/wasmer-host/cookie-jar';
let cookieJar;

async function loadCookies() {
    if (cookieJar) return cookieJar;
    const cache = await caches.open(COOKIE_CACHE);
    const stored = await cache.match(COOKIE_KEY);
    cookieJar = new Map(stored ? Object.entries(await stored.json()) : []);
    return cookieJar;
}

async function storeCookies(setCookies) {
    if (setCookies.length === 0) return;
    const jar = await loadCookies();
    for (const line of setCookies) {
        const [pair, ...attributes] = line.split(';');
        const separator = pair.indexOf('=');
        if (separator < 0) continue;
        const name = pair.slice(0, separator).trim();
        const value = pair.slice(separator + 1).trim();
        const expired = attributes.some((attribute) => {
            const [key, val = ''] = attribute.split('=').map((part) => part.trim().toLowerCase());
            return (key === 'max-age' && Number(val) <= 0) || (key === 'expires' && Date.parse(val) < Date.now());
        });
        if (expired) jar.delete(name);
        else jar.set(name, value);
    }
    const cache = await caches.open(COOKIE_CACHE);
    await cache.put(COOKIE_KEY, new Response(JSON.stringify(Object.fromEntries(jar))));
}

function fetchSite(request) {
    if (!request.referrer) return request.mode === 'navigate' ? 'none' : 'cross-site';
    return new URL(request.referrer).origin === scope.location.origin ? 'same-origin' : 'cross-site';
}

async function cookieHeader() {
    const jar = await loadCookies();
    return [...jar].map(([name, value]) => `${name}=${value}`).join('; ');
}

/*
 * Browser HTTP ingress for @wasmer/sdk.
 *
 * Import this module from a same-origin service worker registered with scope
 * `/`. It deliberately has no dependency on the Wasmer runtime: the worker
 * only transports Fetch requests to a page-owned sandbox over MessagePort.
 */
const scope = globalThis;
let activeRoute;
const REQUEST_TIMEOUT_MS = 300_000;
scope.addEventListener('install', (event) => {
    event.waitUntil(scope.skipWaiting());
});
scope.addEventListener('activate', (event) => {
    event.waitUntil(scope.clients.claim());
});
scope.addEventListener('message', (event) => {
    const message = event.data;
    if (!message || typeof message !== 'object') return;
    if (message.type === 'wasmer-sdk:http-register') {
        const port = event.ports[0];
        if (!port || typeof message.serverId !== 'string') {
            return;
        }
        event.waitUntil(
            (async () => {
                // The newest page wins: after a reload, the previous page and its server are gone.
                if (activeRoute) closeRoute(activeRoute.id);
                registerRoute(message.serverId, port);
            })(),
        );
    }
});
function registerRoute(id, port) {
    const route = { id, port, pending: new Map() };
    activeRoute = route;
    port.addEventListener('message', (event) => {
        receiveResponse(route, event.data);
    });
    port.start();
    port.postMessage({ type: 'wasmer-sdk:http-ready', serverId: id });
    return route;
}
let recovery;
function recoverRoute() {
    if (activeRoute) return Promise.resolve(activeRoute);
    if (!recovery) {
        recovery = discoverRoute().finally(() => {
            recovery = undefined;
        });
    }
    return recovery;
}
async function discoverRoute() {
    const clients = await scope.clients.matchAll({ type: 'window', includeUncontrolled: true });
    const hosts = clients.filter((client) => new URL(client.url).pathname === `${HOST_PATH}host.html`);
    await Promise.all(
        hosts.map(
            (client) =>
                new Promise((resolve) => {
                    const channel = new MessageChannel();
                    const finish = () => {
                        clearTimeout(timer);
                        channel.port1.close();
                        resolve();
                    };
                    const timer = setTimeout(finish, 5_000);
                    channel.port1.onmessage = (event) => {
                        const port = event.ports[0];
                        if (port && typeof event.data?.serverId === 'string') {
                            if (!activeRoute) registerRoute(event.data.serverId, port);
                            else port.close();
                        }
                        finish();
                    };
                    client.postMessage({ type: 'wasmer-sdk:http-recover' }, [channel.port2]);
                }),
        ),
    );
    return activeRoute;
}
// The page that runs the app. Its document gets the cross-origin isolation headers. The Vite plugin
// fills in the page's base path.
const PAGE_PATH = '/demo/';
// Paths of the app that may also open in a tab of their own, such as a shared link. While a page
// runs the app, these go to it; otherwise to the network. Set with the plugin's `appPaths`.
const APP_PATHS = ["/@"];
const isAppPath = (path) => APP_PATHS.some((prefix) => path.startsWith(prefix));

scope.addEventListener('fetch', (event) => {
    const request = event.request;
    const url = new URL(request.url);
    // Other origins, such as Google Fonts, go to the network.
    if (url.origin !== scope.location.origin) return;
    // The host document and its script. The document is nested in the isolated page, so it
    // needs the isolation headers too.
    if (url.pathname.startsWith(HOST_PATH)) {
        if (request.mode === 'navigate') event.respondWith(fetch(request).then(isolated));
        return;
    }

    if (request.mode === 'navigate') {
        // A page of the site. Only the page that runs the app changes: it gets the isolation headers.
        if (request.destination === 'document') {
            if (url.pathname.startsWith(PAGE_PATH)) event.respondWith(fetch(request).then(isolated));
            else if (isAppPath(url.pathname)) event.respondWith(toGuest(request, url));
            return;
        }
        // A navigation inside the app's iframe: a page of the app.
        event.respondWith(toGuest(request, url));
        return;
    }

    event.respondWith(
        (async () => {
            // Requests from the app's documents: the app's iframe, the only nested document of the
            // site, and app paths open in a tab of their own.
            const client = event.clientId ? await scope.clients.get(event.clientId) : undefined;
            const clientPath = client ? new URL(client.url).pathname : '';
            const fromApp =
                (client?.frameType === 'nested' && !clientPath.startsWith(HOST_PATH)) ||
                (client?.frameType === 'top-level' && isAppPath(clientPath));
            if (fromApp) return toGuest(request, url);
            // The runtime's Web Workers need the isolation headers too, to share memory with the page.
            const response = await fetch(request);
            return ['worker', 'sharedworker'].includes(request.destination) ? isolated(response) : response;
        })(),
    );
});

async function toGuest(request, url) {
    const route = activeRoute ?? (await recoverRoute());
    if (!route) return fetch(request);
    return forwardRequest(route, request, url.pathname + url.search);
}

// GitHub Pages can't send these headers. The Wasmer runtime needs them for SharedArrayBuffer.
function isolated(response) {
    const headers = new Headers(response.headers);
    headers.set('cross-origin-opener-policy', 'same-origin');
    headers.set('cross-origin-embedder-policy', 'require-corp');
    return new Response(response.body, { status: response.status, statusText: response.statusText, headers });
}

async function forwardRequest(route, request, path) {
    const requestId = crypto.randomUUID();
    const body = new Uint8Array(await request.arrayBuffer());
    const headers = [...request.headers.entries()].filter(
        ([name]) => !['cookie', 'sec-fetch-site'].includes(name.toLowerCase()),
    );
    headers.push(['sec-fetch-site', fetchSite(request)]);
    // Like a reverse proxy: the guest sees `Host: localhost`, so tell it the origin the browser used.
    headers.push(
        ['x-forwarded-host', scope.location.host],
        ['x-forwarded-proto', scope.location.protocol.slice(0, -1)],
    );
    const cookies = await cookieHeader();
    if (cookies) headers.push(['cookie', cookies]);
    const response = new Promise((resolve, reject) => {
        const timer = setTimeout(() => {
            route.pending.delete(requestId);
            reject(new Error(`guest HTTP request exceeded ${REQUEST_TIMEOUT_MS}ms`));
        }, REQUEST_TIMEOUT_MS);
        route.pending.set(requestId, { resolve, reject, timer });
    });
    route.port.postMessage(
        {
            type: 'wasmer-sdk:http-request',
            serverId: route.id,
            requestId,
            method: request.method,
            path,
            headers,
            body,
        },
        [body.buffer],
    );
    try {
        return await response;
    } catch (error) {
        return new Response(error instanceof Error ? error.message : String(error), {
            status: 502,
            headers: {
                'content-type': 'text/plain; charset=utf-8',
                'cross-origin-embedder-policy': 'require-corp',
                'cross-origin-opener-policy': 'same-origin',
                'cross-origin-resource-policy': 'cross-origin',
            },
        });
    }
}
function receiveResponse(route, value) {
    const message = value;
    if (
        !message ||
        message.type !== 'wasmer-sdk:http-response' ||
        message.serverId !== route.id ||
        typeof message.requestId !== 'string'
    ) {
        if (message?.type === 'wasmer-sdk:http-close' && message.serverId === route.id) {
            closeRoute(route.id);
        }
        return;
    }
    const pending = route.pending.get(message.requestId);
    if (!pending) return;
    route.pending.delete(message.requestId);
    clearTimeout(pending.timer);
    if (message.error) {
        pending.reject(new Error(message.error));
        return;
    }
    const status = message.status ?? 502;
    const bodyAllowed = status >= 200 && status !== 204 && status !== 205 && status !== 304;
    const body = message.body ? Uint8Array.from(message.body).buffer : null;
    const setCookies = [];
    const headers = new Headers();
    const pairs = Array.isArray(message.headers) ? message.headers : Object.entries(message.headers ?? {});
    for (const [name, value] of pairs) {
        if (name.toLowerCase() === 'set-cookie') setCookies.push(value);
        // The page shows the app in an iframe, which this header would forbid.
        else if (name.toLowerCase() !== 'x-frame-options') headers.append(name, value);
    }
    // Preserve cross-origin isolation when the host page uses SharedArrayBuffer.
    headers.set('cross-origin-embedder-policy', 'require-corp');
    headers.set('cross-origin-opener-policy', 'same-origin');
    // The HTTP host may live on a dedicated origin and be embedded by the app.
    headers.set('cross-origin-resource-policy', 'cross-origin');
    const resolve = pending.resolve;
    pending.resolve = (response) =>
        storeCookies(setCookies).then(
            () => resolve(response),
            () => resolve(response),
        );
    pending.resolve(
        new Response(bodyAllowed ? body : null, {
            status,
            statusText: message.statusText,
            headers,
        }),
    );
}
function closeRoute(id) {
    const route = activeRoute;
    if (!route || route.id !== id) return;
    activeRoute = undefined;
    for (const pending of route.pending.values()) {
        clearTimeout(pending.timer);
        pending.reject(new Error('the Wasmer browser server was closed'));
    }
    route.pending.clear();
    route.port.close();
}
export {};
