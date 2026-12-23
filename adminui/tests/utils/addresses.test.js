import { readdirSync, readFileSync } from "node:fs";
import { dirname, join, resolve, sep } from "node:path";
import { fileURLToPath } from "node:url";
import { describe, expect, it } from "vitest";
import { UnmanageableNameError, userAddress } from "../../src/utils/address.js";

const SOURCE_DIR = resolve(dirname(fileURLToPath(import.meta.url)), "../../src");
const ADDRESS_MODULE = "utils/address.js";
const ADDRESSES_WITHOUT_A_NAME = [
    "/api/backup",
    "/api/entity/types",
    "/api/entity/types/name",
    "/api/query",
    "/api/security/login",
    "/api/security/logout",
    "/api/security/me",
    "/api/security/user",
];
const WRITTEN_ADDRESS = /(["'`])(\/(?:api|kv)\b(?:(?!\1)[^\n])*)\1(\s*(?:\+|\.concat\b))?/g;
const ACCOUNT_ADDRESS_WITHOUT_ENCODING = /\bapiAddress\(\s*(["'`])(?:security|acl)\1/g;

function namedByHand(source) {
    const written = [...source.matchAll(WRITTEN_ADDRESS)]
        .filter(([, , address, joined]) => joined || !ADDRESSES_WITHOUT_A_NAME.includes(address))
        .map(([literal]) => literal);

    return [...written, ...(source.match(ACCOUNT_ADDRESS_WITHOUT_ENCODING) ?? [])];
}

const sources = readdirSync(SOURCE_DIR, { recursive: true })
    .map((file) => file.split(sep).join("/"))
    .filter((file) => /\.(jsx?|tsx?)$/.test(file) && file !== ADDRESS_MODULE)
    .map((file) => [file, readFileSync(join(SOURCE_DIR, file), "utf8")]);

describe("addresses holding a name", () => {
    it("are only built by apiAddress, userAddress and aclAddress", () => {
        const offenders = sources.flatMap(([file, source]) => namedByHand(source).map((found) => `${file}: ${found}`));

        expect(
            offenders,
            "Build an address that holds a type, an id or a hook with apiAddress, and one that holds an account "
            + "with userAddress or aclAddress. A new address without any name goes into ADDRESSES_WITHOUT_A_NAME."
        ).toEqual([]);
    });

    it("are looked for in the hooks that reach the accounts", () => {
        expect(sources.map(([file]) => file))
            .toEqual(expect.arrayContaining(["hooks/user/useUsers.js", "hooks/acl/useACL.js"]));
    });

    it.each([
        "apiFetch(`/api/security/user/`+username+`/password`)",
        "apiFetch(`/api/security/user/${username}`)",
        "apiFetch(\"/api/acl/\" + username)",
        "apiFetch(`/api/acl/${username}/${entity}/default`)",
        "apiFetch(\"/api/security/user\" + \"/\" + username)",
        "apiFetch(\"/api/security/user\".concat(\"/\", username))",
        "apiFetch(`/kv/${key}`)",
        "const PREFIX = \"/api/\";",
        "apiFetch(apiAddress(\"security\", \"user\", username))",
        "apiFetch(apiAddress(\"acl\", username))",
    ])("are recognised when written by hand: %s", (source) => {
        expect(namedByHand(source)).not.toEqual([]);
    });

    it.each([
        "apiFetch(\"/api/security/user\")",
        "apiFetch(apiAddress(\"hook\", entity))",
        "apiFetch(userAddress(username, \"role\"))",
        "apiFetch(aclAddress(username, entity, \"default\"))",
    ])("are accepted when built by the helpers: %s", (source) => {
        expect(namedByHand(source)).toEqual([]);
    });
});

describe("an account name in an address", () => {
    it.each([
        "a/b",
        "a b",
        "a\tb",
        "a\u0085b",
        "a\u00a0b",
        "a\u2003b",
        "a\u3000b",
        "a\u0001b",
        "a\u007fb",
        "\u00e9".repeat(65),
        `#${"a".repeat(128)}`,
    ])("is refused when the server would not decode it: %j", (name) => {
        expect(() => userAddress(name)).toThrow(UnmanageableNameError);
    });

    it.each([
        "a\u00adb",
        "a\u200bb",
        "a\ufeffb",
        "\u00e9".repeat(64),
        `#${"a".repeat(127)}`,
        "a".repeat(200),
    ])("is sent when the server reads it back: %j", (name) => {
        expect(userAddress(name)).toBe(`/api/security/user/${encodeURIComponent(name)}`);
    });
});
