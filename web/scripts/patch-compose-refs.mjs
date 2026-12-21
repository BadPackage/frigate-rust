import { readFileSync, writeFileSync } from "node:fs";

const root = new URL(
  "../node_modules/@radix-ui/react-compose-refs/",
  import.meta.url,
);
const { version } = JSON.parse(
  readFileSync(new URL("package.json", root), "utf8"),
);
if (version !== "1.1.5") {
  throw new Error("Review the compose-refs patch for version " + version);
}

// Keep the callback stable when Radix callers pass new refs each render.
const original = "  return React.useCallback(composeRefs(...refs), refs);";
const patched = `  const refsRef = React.useRef(refs);
  React.useLayoutEffect(() => {
    refsRef.current = refs;
  });
  return React.useCallback((node) => {
    let hasCleanup = false;
    const cleanups = refsRef.current.map((ref) => {
      const cleanup = setRef(ref, node);
      if (!hasCleanup && typeof cleanup === "function") {
        hasCleanup = true;
      }
      return cleanup;
    });
    if (hasCleanup) {
      return () => {
        for (let i = 0; i < cleanups.length; i++) {
          const cleanup = cleanups[i];
          if (typeof cleanup === "function") {
            cleanup();
          } else {
            setRef(refsRef.current[i], null);
          }
        }
      };
    }
  }, []);`;

for (const name of ["index.js", "index.mjs"]) {
  const file = new URL("dist/" + name, root);
  const source = readFileSync(file, "utf8");
  if (source.includes(patched)) continue;
  if (source.split(original).length !== 2) {
    throw new Error("Unexpected compose-refs source in " + name);
  }
  writeFileSync(file, source.replace(original, patched));
}
