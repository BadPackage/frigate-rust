// Configuration paths use dotted keys or explicit segments for literal dots.
type Path = string | readonly (string | number)[];

function segments(root: unknown, path: Path) {
  if (typeof path !== "string") return path;
  if (root && typeof root === "object" && Object.hasOwn(root, path))
    return [path];
  return path.replace(/\[(\d+)\]/g, ".$1").split(".");
}

export function getPath<T = unknown>(root: unknown, path: Path): T | undefined {
  let current = root;
  for (const key of segments(root, path)) {
    if (!current || typeof current !== "object" || !Object.hasOwn(current, key))
      return;
    current = (current as Record<string, unknown>)[key];
  }
  return current as T | undefined;
}

export function setPath(
  root: object,
  path: Path,
  value: unknown,
  objectsOnly = false,
) {
  const keys = segments(root, path);
  if (
    !keys.length ||
    keys.some(
      (key) =>
        key === "__proto__" || key === "constructor" || key === "prototype",
    )
  )
    return;
  let current = root as Record<string, unknown>;
  for (let i = 0; i < keys.length - 1; i++) {
    const key = keys[i];
    if (
      !Object.hasOwn(current, key) ||
      !current[key] ||
      typeof current[key] !== "object"
    ) {
      const index = /^(0|[1-9]\d*)$/.test(String(keys[i + 1]));
      current[key] = index && !objectsOnly ? [] : {};
    }
    current = current[key] as Record<string, unknown>;
  }
  current[keys[keys.length - 1]] = value;
}

export function removePath(root: object, path: string) {
  const keys = segments(root, path);
  const parent = getPath<Record<string, unknown>>(root, keys.slice(0, -1));
  if (parent && typeof parent === "object")
    delete parent[keys[keys.length - 1]];
}

// Section definitions can contain callbacks. Treat them as leaves. Profile
// arrays replace defaults, while camera clone payloads combine by index.
export function mergeConfig<T extends object>(
  target: T,
  source: object,
  mergeArrays = false,
): T {
  const result = target as Record<string, unknown>;
  for (const [key, value] of Object.entries(source)) {
    if (key === "__proto__" || value === undefined) continue;
    const prev = Object.hasOwn(result, key) ? result[key] : undefined;
    if (Array.isArray(value)) {
      result[key] = mergeArrays
        ? mergeConfig(Array.isArray(prev) ? prev : [], value, true)
        : value;
    } else if (
      value &&
      typeof value === "object" &&
      Object.getPrototypeOf(value) === Object.prototype
    ) {
      const base =
        prev && typeof prev === "object" && !Array.isArray(prev) ? prev : {};
      result[key] = mergeConfig(base, value, mergeArrays);
    } else {
      result[key] = value;
    }
  }
  return target;
}
