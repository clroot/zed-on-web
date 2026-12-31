// Starts the installed app quickly, and shows its shell while the server is unreachable. Everything
// that isn't handled here, above all `/api/*` and `/ws*`, goes to the network untouched.

const CACHE_NAME = "zed-on-web-v1";
// The names that Trunk generates change with the content of the file.
const HASHED_ASSET = /^\/[^/]+-[0-9a-f]{16}(_bg)?\.(wasm|js)$/;

self.addEventListener("install", () => self.skipWaiting());

self.addEventListener("activate", (event) => {
  event.waitUntil(
    (async () => {
      const names = await caches.keys();
      await Promise.all(names.filter((name) => name !== CACHE_NAME).map((name) => caches.delete(name)));
      await self.clients.claim();
    })(),
  );
});

self.addEventListener("fetch", (event) => {
  const { request } = event;
  const url = new URL(request.url);
  const isIndex = url.pathname === "/" || url.pathname === "/index.html";
  if (
    request.method !== "GET" ||
    url.origin !== self.location.origin ||
    url.pathname.startsWith("/ws") ||
    url.pathname.startsWith("/api/") ||
    // Also keeps the token in `/?token=<TOKEN>` out of the cache. The page is the same for every
    // folder.
    [...url.searchParams.keys()].some((name) => !isIndex || name !== "folder")
  ) {
    return;
  }
  if (HASHED_ASSET.test(url.pathname)) {
    event.respondWith(cacheFirst(event));
  } else if (isIndex) {
    event.respondWith(networkFirst(event));
  }
});

async function openCache() {
  try {
    return await caches.open(CACHE_NAME);
  } catch (error) {
    console.warn("The cache is not available:", error);
    return null;
  }
}

async function cacheFirst(event) {
  const cache = await openCache();
  const cached = await cache?.match(event.request.url);
  if (cached) {
    return cached;
  }
  const response = await fetch(event.request);
  if (response.status === 200) {
    event.waitUntil(store(cache, event.request.url, response.clone()));
  }
  return response;
}

async function networkFirst(event) {
  const cache = await openCache();
  const indexUrl = new URL("/", self.location.origin).href;
  let response;
  try {
    response = await fetch(event.request);
  } catch (error) {
    const cached = await cache?.match(indexUrl);
    if (cached) {
      return cached;
    }
    throw error;
  }
  if (response.status === 200 && !response.redirected) {
    const copy = response.clone();
    event.waitUntil(
      (async () => {
        await removeOutdatedAssets(cache, await copy.clone().text());
        await store(cache, indexUrl, copy);
      })(),
    );
  }
  return response;
}

async function store(cache, url, response) {
  try {
    await cache?.put(url, response);
  } catch (error) {
    // The page works without it, for example when the quota is exceeded.
    console.warn(`Could not cache ${url}:`, error);
  }
}

async function removeOutdatedAssets(cache, index) {
  for (const request of (await cache?.keys()) ?? []) {
    const { pathname } = new URL(request.url);
    if (HASHED_ASSET.test(pathname) && !index.includes(pathname.slice(1))) {
      await cache.delete(request);
    }
  }
}
