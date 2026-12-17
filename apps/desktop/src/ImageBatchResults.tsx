import { useState, type ReactNode } from 'react';
import { MediaPreview } from './Media';
import type { Artifact } from './types';
import { Button } from './ui';

// Limit simultaneous full-resolution previews even for large runs.
const pageSize = 4;

export function ImageBatchResults({ images, count, active, saveButton }: {
  images: Artifact[];
  count: number;
  active: boolean;
  saveButton: (image: Artifact) => ReactNode;
}) {
  const [page, setPage] = useState(0);
  const pages = Math.max(1, Math.ceil(images.length / pageSize));
  const current = Math.min(page, pages - 1);
  const start = current * pageSize;
  return <section className="image-batch" aria-label="生成的图片">
    <div className="image-batch-header">
      <strong role="status">{active
        ? `已生成 ${images.length} / ${count} 张`
        : `共 ${images.length} 张图片`}</strong>
      {pages > 1 && <div className="image-batch-pages">
        <Button disabled={current === 0} onClick={() => setPage(current - 1)}>上一页</Button>
        <span>{current + 1} / {pages}</span>
        <Button disabled={current + 1 === pages} onClick={() => setPage(current + 1)}>下一页</Button>
      </div>}
    </div>
    <div className="image-batch-grid">
      {images.slice(start, start + pageSize).map((image, index) => {
        const number = image.image_index ?? start + index + 1;
        return <article key={image.id} aria-label={`第 ${number} 张图片`}>
          <MediaPreview artifact={image} name={`第 ${number} 张生成结果`} autoLoad />
          <div className="image-batch-info">
            <span>第 {number} 张 · 种子 {image.seed}</span>
            {!active && saveButton(image)}
          </div>
        </article>;
      })}
    </div>
  </section>;
}
