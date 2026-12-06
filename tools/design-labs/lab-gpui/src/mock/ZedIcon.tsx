import { fileIconPair, folderIconPair, type IconPair } from "./pierreIcons";

/** A Pierre icon (pierreIcons.ts): the dark SVG in dark mode, the light one in light mode. */
export function ThemeIcon({ icon }: { icon: IconPair }) {
  return (
    <span aria-hidden="true" className="icon theme-icon">
      <img className="theme-icon-dark" src={icon.dark} alt="" />
      <img className="theme-icon-light" src={icon.light} alt="" />
    </span>
  );
}
export const ZedFileIcon = ({ path }: { path: string }) => <ThemeIcon icon={fileIconPair(path)} />;
export const ZedFolderIcon = ({ path, open }: { path: string; open: boolean }) => (
  <ThemeIcon icon={folderIconPair(path, open)} />
);
