// How a saved file is typed, and how much may be collected in memory when the
// browser cannot write straight to a chosen file (Safari).
export const MEMORY_DOWNLOAD_LIMIT=512*1024*1024;
// Active types are saved as octet-stream, so that a browser never opens them on this site.
const DOWNLOAD_TYPES=['image/png','image/jpeg','image/gif','image/webp','image/bmp','application/pdf','text/plain','text/csv','application/json'];
export function downloadType(type){return DOWNLOAD_TYPES.includes(type)?type:'application/octet-stream';}
