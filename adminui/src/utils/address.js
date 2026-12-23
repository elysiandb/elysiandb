export class UnmanageableNameError extends Error {}

export function apiAddress(...parts) {
    if (parts.some((part) => typeof part !== "string" || part === "" || part.includes("/"))) {
        throw new UnmanageableNameError();
    }

    const path = `/api/${parts.join("/")}`;
    const url = new URL(path, window.location.origin);

    if (url.pathname !== path || url.search || url.hash) {
        throw new UnmanageableNameError();
    }

    return path;
}
