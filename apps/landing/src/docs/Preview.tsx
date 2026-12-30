import { PREVIEW_URL, PREVIEW_VERSION, type DocPreview } from "./previews";

export function Preview({ preview }: { preview: DocPreview }) {
  const { images } = preview;
  const { width, height } = images[0]!;
  return (
    <figure className="docs-preview">
      <div className="docs-preview-stage" data-count={images.length}>
        {images.map((image) => (
          <div key={image.file} className="docs-preview-item">
            {image.label ? <span className="docs-preview-label mono">{image.label}</span> : null}
            <img
              src={`${PREVIEW_URL}${image.file}`}
              alt={image.alt}
              width={image.width}
              height={image.height}
              loading="lazy"
              decoding="async"
            />
          </div>
        ))}
      </div>
      <figcaption>
        <span>Rendered by akort-design {PREVIEW_VERSION}</span>
        <span className="mono">
          {width} × {height}
        </span>
      </figcaption>
    </figure>
  );
}
