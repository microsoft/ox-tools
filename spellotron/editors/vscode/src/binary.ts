import { accessSync, constants, statSync } from "node:fs";
import { posix, win32 } from "node:path";

type Access = (path: string, mode: number) => void;
type IsFile = (path: string) => boolean;

function isRegularFile(path: string): boolean {
  return statSync(path, { throwIfNoEntry: false })?.isFile() ?? false;
}

export function findOnPath(
  name: string,
  environment: NodeJS.ProcessEnv = process.env,
  platform: NodeJS.Platform = process.platform,
  access: Access = accessSync,
  isFile: IsFile = isRegularFile,
): string | undefined {
  const path = environment.PATH;
  if (path === undefined) {
    return undefined;
  }

  const windows = platform === "win32";
  const extensions = windows
    ? (environment.PATHEXT ?? ".COM;.EXE;.BAT;.CMD").split(";")
    : [""];
  const paths = windows ? win32 : posix;

  for (const directory of path.split(paths.delimiter)) {
    if (directory === "") {
      continue;
    }

    for (const extension of extensions) {
      const candidate = paths.join(directory, name + extension);

      try {
        // X_OK also grants searchable directories, so require a regular file too.
        access(candidate, constants.X_OK);
        if (isFile(candidate)) {
          return candidate;
        }
      } catch {
        // Continue with the next executable form or PATH entry.
      }
    }
  }

  return undefined;
}
