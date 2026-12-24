import { baseUrl } from "./baseUrl";

export const apiBase = `${baseUrl}api/`;
export const apiHeaders = { "X-CSRF-TOKEN": "1", "X-CACHE-BYPASS": "1" };

type RequestOptions = {
  params?: Record<string, unknown>;
  headers?: Record<string, string>;
  timeout?: number;
  signal?: AbortSignal;
  responseType?: "blob";
};

type ApiResponse<T> = {
  data: T;
  statusText: string;
  status: number;
  headers: Headers;
};

export class ApiError<T = { message?: string; detail?: string }> extends Error {
  constructor(
    message: string,
    readonly response?: ApiResponse<T>,
  ) {
    super(message);
    this.name = "ApiError";
  }
}

function requestUrl(path: string, params: RequestOptions["params"]) {
  const url = new URL(path.replace(/^\/+/, ""), apiBase);
  if (url.origin !== window.location.origin)
    throw new Error("Invalid API origin");
  if (params) {
    // Preserve existing query strings, including key-only config updates.
    const query = new URLSearchParams();
    for (const [key, value] of Object.entries(params)) {
      if (value == null) continue;
      if (Array.isArray(value)) {
        for (const entry of value) {
          if (entry != null) query.append(key + "[]", String(entry));
        }
      } else {
        query.append(key, String(value));
      }
    }
    if (query.size)
      url.search +=
        (url.search ? "&" : "?") + query.toString().replaceAll("%3A", ":");
  }
  return url;
}

async function readBody(
  response: Response,
  type: RequestOptions["responseType"],
) {
  if (type === "blob") return response.blob();
  const text = await response.text();
  if (!text) return text;
  try {
    return JSON.parse(text) as unknown;
  } catch {
    // Configuration, logs and version endpoints also return plain text.
    return text;
  }
}

async function request<T>(
  method: string,
  path: string,
  data?: unknown,
  options: RequestOptions = {},
): Promise<ApiResponse<T>> {
  const headers = new Headers({ ...apiHeaders, ...options.headers });
  let body: BodyInit | undefined;
  if (data instanceof FormData) {
    headers.delete("Content-Type");
    body = data;
  } else if (typeof data === "string" || data instanceof Blob) {
    body = data;
  } else if (data !== undefined) {
    headers.set("Content-Type", "application/json");
    body = JSON.stringify(data);
  }
  const controller = new AbortController();
  const abort = () => controller.abort();
  if (options.signal?.aborted) abort();
  options.signal?.addEventListener("abort", abort);
  const timer = options.timeout
    ? setTimeout(abort, options.timeout)
    : undefined;
  try {
    const response = await fetch(requestUrl(path, options.params), {
      method,
      headers,
      body,
      signal: controller.signal,
      mode: "same-origin",
    });
    const result = {
      data: await readBody(response, options.responseType),
      status: response.status,
      statusText: response.statusText,
      headers: response.headers,
    };
    if (!response.ok)
      throw new ApiError(
        `Request failed with status code ${response.status}`,
        result,
      );
    return result as ApiResponse<T>;
  } catch (error) {
    if (error instanceof ApiError || options.signal?.aborted) throw error;
    throw new ApiError(
      controller.signal.aborted ? "Request timed out" : "Network error",
    );
  } finally {
    clearTimeout(timer);
    options.signal?.removeEventListener("abort", abort);
  }
}

const send =
  (method: string) =>
  <T = unknown>(path: string, data?: unknown, options?: RequestOptions) =>
    request<T>(method, path, data, options);

const apiClient = {
  get: <T = unknown>(path: string, options?: RequestOptions) =>
    request<T>("GET", path, undefined, options),
  delete: <T = unknown>(
    path: string,
    options?: RequestOptions & { data?: unknown },
  ) => request<T>("DELETE", path, options?.data, options),
  post: send("POST"),
  put: send("PUT"),
  patch: send("PATCH"),
  isApiError: <T = { message?: string; detail?: string }>(
    error: unknown,
  ): error is ApiError<T> => error instanceof ApiError,
};
export default apiClient;

export type Profile = {
  username: string;
  role?: string;
  allowed_cameras?: string[];
};
