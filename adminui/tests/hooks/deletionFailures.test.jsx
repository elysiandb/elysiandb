import { act, renderHook } from "@testing-library/react";
import { describe, expect, it, vi } from "vitest";
import { ToastProvider } from "../../src/components/notification/ToastProvider.jsx";
import { useEntities } from "../../src/hooks/entity/useEntities.js";
import { useEntityTypeActions } from "../../src/hooks/entity/useEntityTypeActions.js";
import { useUsers } from "../../src/hooks/user/useUsers.js";

const DELETIONS = [
    ["a document", useEntities, (api) => api.dropEntity("book", "1"), "/api/book/1", "Failed to delete \"1\""],
    ["a type", useEntityTypeActions, (api) => api.dropEntityType("book"), "/api/book", "Failed to delete \"book\""],
    ["an account", useUsers, (api) => api.deleteUser("alice", ""), "/api/security/user/alice", "Failed to delete user"],
];

describe("a deletion answered with 404", () => {
    it.each(DELETIONS)("is reported as an error for %s", async (_, useSubject, deletion, path, message) => {
        const fetchMock = vi.fn(async () => new Response("Not Found", { status: 404 }));
        vi.stubGlobal("fetch", fetchMock);
        const { result } = renderHook(() => useSubject(), { wrapper: ToastProvider });
        let rejected = false;

        await act(async () => {
            await deletion(result.current).catch(() => {
                rejected = true;
            });
        });

        expect(fetchMock.mock.calls.map(([url, options]) => [options.method, url]))
            .toEqual([["DELETE", `${window.location.origin}${path}`]]);
        expect(rejected).toBe(true);
        expect([...document.querySelectorAll(".toast-item")].map((toast) => [toast.className, toast.textContent]))
            .toEqual([["toast-item error", message]]);
    });
});
