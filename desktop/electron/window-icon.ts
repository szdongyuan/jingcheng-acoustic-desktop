import path from "node:path";

type WindowIconOptions = {
  isPackaged: boolean;
  resourcesPath: string;
  baseDir: string;
  exists: (file: string) => boolean;
};

export function resolveWindowIconPath({ isPackaged, resourcesPath, baseDir, exists }: WindowIconOptions): string | undefined {
  const candidate = isPackaged
    ? path.join(resourcesPath, "icon", "logo.ico")
    : path.resolve(baseDir, "..", "..", "assets", "logo.ico");
  return exists(candidate) ? candidate : undefined;
}
