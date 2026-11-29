export function speechApiConsentKey(baseUrl: string) {
  return `asr:${baseUrl.trim().replace(/\/+$/, "")}`;
}
