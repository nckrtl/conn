import { Icon } from "./Icon";

const samples = import.meta.glob<string>(
  [
    "../../../lab-shared/images/{antigravity,claude-code,codex,cursor,grok,opencode}-320.webp",
    "../../../lab-shared/images/{t3-code-lime,t3-code-nightly-clouds}-320.webp",
    "../../../lab-shared/images/{app-desktop,social-card}.webp",
    "../../image-preview/handoff.webp",
    "../../../lab-shared/images/mobile-workspace-split.png",
  ],
  { eager: true, import: "default", query: "?url" },
);

export const sampleImages = Object.entries(samples).map(([path, src]) => ({
  name: path.slice(path.lastIndexOf("/") + 1),
  src,
}));
export type SampleImage = (typeof sampleImages)[number];

const comparisonImages = [
  "handoff.webp",
  "t3-code-lime-320.webp",
  "claude-code-320.webp",
  "app-desktop.webp",
  "codex-320.webp",
].map((name) => sampleImages.find((image) => image.name === name)!);

export function ImageLayoutExamples() {
  return [1, 2, 3, 5].map((count) => (
    <ImageMessage
      key={count}
      images={comparisonImages.slice(0, count)}
      text={count === 1 ? "1 image" : `${count} images`}
    />
  ));
}

export function ImageMessage({ images, text }: { images: SampleImage[]; text: string }) {
  return (
    <div className="bubble image-message">
      {text && <span>{text}</span>}
      <ImageAttachments images={images} />
    </div>
  );
}

export function ImageAttachments({
  images,
  onRemove,
}: {
  images: SampleImage[];
  onRemove?: (image: SampleImage) => void;
}) {
  return (
    <div className={onRemove ? "staged-images" : "sent-images"}>
      {images.map((image, index) => (
        <div
          className="attachment-cell"
          key={image.name}
          data-tip={uploadTip(image, onRemove ? demoUpload(index) : undefined)}
          data-upload={onRemove ? demoUpload(index)?.status : undefined}
        >
          <img src={image.src} alt={image.name} />
          {onRemove && <UploadOverlay upload={demoUpload(index)} />}
          {onRemove && (
            <button aria-label={`Remove ${image.name}`} onClick={() => onRemove(image)}>
              <Icon name="close" />
            </button>
          )}
        </div>
      ))}
    </div>
  );
}

/** A staged image's upload (the core's `UploadStatus`), which starts when it is attached. */
type Upload =
  | { status: "uploading"; progress: number }
  | { status: "ready" }
  | { status: "failed"; reason: string };

/** `?uploads=demo` shows one upload of each kind on the staged images. */
function demoUpload(index: number): Upload | undefined {
  if (new URLSearchParams(location.search).get("uploads") !== "demo") return undefined;
  return [
    { status: "ready" } as const,
    { status: "uploading", progress: 0.45 } as const,
    { status: "failed", reason: "Connection lost" } as const,
  ][index];
}

function uploadTip(image: SampleImage, upload: Upload | undefined) {
  if (upload?.status === "uploading") return `${image.name} · Uploading ${Math.round(upload.progress * 100)}%`;
  if (upload?.status === "failed") return `${image.name} · ${upload.reason}. Click to retry.`;
  return image.name;
}

/** Uploading: a scrim and a still ring with the share sent. Failed: the retry glyph on a scrim
    and a red border; a click retries. Ready shows nothing. */
function UploadOverlay({ upload }: { upload: Upload | undefined }) {
  if (upload?.status === "uploading") {
    const r = 9;
    const c = 2 * Math.PI * r;
    return (
      <span className="upload-overlay" aria-hidden>
        <svg width="22" height="22" viewBox="0 0 24 24">
          <circle cx="12" cy="12" r={r} className="upload-track" />
          <circle
            cx="12"
            cy="12"
            r={r}
            className="upload-progress"
            strokeDasharray={`${c * Math.max(0.04, upload.progress)} ${c}`}
            transform="rotate(-90 12 12)"
          />
        </svg>
      </span>
    );
  }
  if (upload?.status === "failed")
    return (
      <span className="upload-overlay upload-failed" role="button" aria-label="Retry upload">
        <Icon name="refresh" />
      </span>
    );
  return null;
}
