/**
 * Where an image lives in the bucket. Paths are derived from `file_name` (the md5) and
 * `file_ext` and never stored. The thumbnail keeps the image's own extension, because no
 * image is ever converted to another format. An animated image (`animated`) has no thumbnail;
 * its thumbnail path names nothing. Spelled again in Rust as `src-tauri/src/paths.rs`,
 * which is the side that writes them — keep the two in step.
 *
 * Nothing here reads the environment: the base is an argument, which each host supplies.
 */

export const COLLECTION_POST_PREFIX = 'collections/posts'
export const COLLECTION_THUMB_PREFIX = 'collections/thumbs'

export function collectionImagePath(fileName: string, fileExt: string): string {
  return `${COLLECTION_POST_PREFIX}/${fileName}.${fileExt}`
}

export function collectionThumbnailPath(fileName: string, fileExt: string): string {
  return `${COLLECTION_THUMB_PREFIX}/${fileName}.${fileExt}`
}

/** The public URL of a stored object. `base` has no trailing slash. */
export function imageUrl(base: string, path: string): string {
  return `${base}/${path}`
}

/**
 * A thumbnail's shorter side is 360px when the upload has that many, inside a 1024×768 cap
 * (`thumb_size` in `src-tauri/src/compress.rs`). `THUMB_MAX_HEIGHT` is the tallest a grid
 * row is drawn — the height every thumbnail up to 2:1 is guaranteed to have, not the
 * thumbnail's own height bound (which is 768).
 *
 * The 2:1 cap is the tile's shape, not the thumbnail's: a thumbnail keeps the post's ratio.
 * Posts uploaded before app 0.4.0 have thumbnails bounded to 720×360, so a wider post's
 * thumb is under 360 tall; laying it out wider than 2:1 would upscale it. New thumbnails are
 * ≥360 tall up to 1024:360, so raise this only once the old ones are regenerated.
 */
export const THUMB_MAX_HEIGHT = 360
export const THUMB_MAX_RATIO = 2
