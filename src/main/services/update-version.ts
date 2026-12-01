// Fork: version comparison for update checks (pure, unit tested).
// Four parts: fork-only releases are X.Y.Z-N (valid semver for the build)
// on top of upstream X.Y.Z; N is read as the fourth part.
const VERSION_PARTS = 4;

const parseVersion = (version: string) =>
  version
    .replace(/^v/i, "")
    .split(/[.-]/)
    .slice(0, VERSION_PARTS)
    .map((part) => Number.parseInt(part, 10) || 0);

export const compareVersions = (left: string, right: string) => {
  const a = parseVersion(left);
  const b = parseVersion(right);

  for (let index = 0; index < VERSION_PARTS; index++) {
    if ((a[index] ?? 0) !== (b[index] ?? 0)) {
      return (a[index] ?? 0) > (b[index] ?? 0) ? 1 : -1;
    }
  }

  return 0;
};
