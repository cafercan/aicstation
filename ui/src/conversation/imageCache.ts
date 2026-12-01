/** Characters of `data:` URLs the cache holds at most (base64: ~12 MB of images). */
export const IMAGE_CACHE_CHARS = 16 * 1024 * 1024;

/**
 * Small LRU of image `data:` URLs; key `"<sessionId>:<offset>:<ordinal>"`.
 * Bounded by count and by total length, since one screenshot can be several
 * MB; the newest entry always stays, however large.
 */
export function createImageCache(max = 30, maxChars = IMAGE_CACHE_CHARS) {
  const m = new Map<string, string>();
  let chars = 0;
  const drop = (key: string) => {
    const v = m.get(key);
    if (v === undefined) return;
    chars -= v.length;
    m.delete(key);
  };
  return {
    get(key: string): string | undefined {
      const v = m.get(key);
      if (v === undefined) return undefined;
      m.delete(key);
      m.set(key, v);
      return v;
    },
    set(key: string, url: string): void {
      drop(key);
      m.set(key, url);
      chars += url.length;
      while (m.size > 1 && (m.size > max || chars > maxChars)) drop(m.keys().next().value as string);
    },
  };
}
