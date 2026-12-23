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

const MAX_DECODED_NAME_BYTES = 128;
const NEVER_IN_A_DECODED_NAME = /[/\p{White_Space}\p{Cc}]/u;

function accountPart(name) {
    if (typeof name !== "string") {
        return name;
    }

    const part = encodeURIComponent(name);
    const keptAsReceived = NEVER_IN_A_DECODED_NAME.test(name)
        || new TextEncoder().encode(name).length > MAX_DECODED_NAME_BYTES;

    if (part !== name && keptAsReceived) {
        throw new UnmanageableNameError();
    }

    return part;
}

export const userAddress = (username, ...rest) => apiAddress("security", "user", accountPart(username), ...rest);

export const aclAddress = (username, ...rest) => apiAddress("acl", accountPart(username), ...rest);

export const spelledOut = (name) => Array.from(
    new TextEncoder().encode(name),
    (byte) => `%${byte.toString(16).toUpperCase().padStart(2, "0")}`
).join("");
