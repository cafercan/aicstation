import { expect, test } from "vitest";
import { createImageCache } from "./imageCache";

test("get returns what was set", () => {
  const c = createImageCache();
  expect(c.get("a")).toBeUndefined();
  c.set("a", "u1");
  expect(c.get("a")).toBe("u1");
});

test("evicts the least recently used at 31", () => {
  const c = createImageCache();
  for (let i = 0; i < 30; i++) c.set(`k${i}`, `u${i}`);
  c.get("k0"); // k1 is now the oldest
  c.set("k30", "u30");
  expect(c.get("k1")).toBeUndefined();
  expect(c.get("k0")).toBe("u0");
  expect(c.get("k30")).toBe("u30");
});

test("total length is bounded: the oldest go first, the newest always stays", () => {
  const c = createImageCache(30, 10);
  c.set("a", "1234"); c.set("b", "5678");
  c.set("c", "90ab"); // 12 > 10: a goes
  expect(c.get("a")).toBeUndefined();
  expect(c.get("b")).toBe("5678");
  c.set("big", "x".repeat(50)); // larger than the budget alone
  expect(c.get("b")).toBeUndefined();
  expect(c.get("c")).toBeUndefined();
  expect(c.get("big")).toHaveLength(50);
  c.set("big", "y"); // replacing frees the old length
  c.set("d", "1234567");
  expect(c.get("big")).toBe("y");
  expect(c.get("d")).toBe("1234567");
});

test("set on an existing key refreshes it", () => {
  const c = createImageCache(2);
  c.set("a", "1"); c.set("b", "2"); c.set("a", "3"); c.set("c", "4");
  expect(c.get("b")).toBeUndefined();
  expect(c.get("a")).toBe("3");
});
