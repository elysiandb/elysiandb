import { act, renderHook, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ToastProvider } from "../../src/components/notification/ToastProvider.jsx";
import { useEntities } from "../../src/hooks/entity/useEntities.js";
import { useEntityTypeActions } from "../../src/hooks/entity/useEntityTypeActions.js";
import { useEntityTypes } from "../../src/hooks/entity/useEntityTypes.js";
import { useHooks } from "../../src/hooks/hook/useHooks.js";
import EntityTypesList from "../../src/pages/EntityTypesList.jsx";
import { UnmanageableNameError } from "../../src/utils/address.js";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const MESSAGE = "This name cannot be managed from the interface: nothing was changed. The documentation explains this limit.";

const UNMANAGEABLE = [
    "", "#1", "?1", "book#x", "book?x", "book#", "book?", ".", "..", "%2E", "%2e%2E",
    "a/b", "/", "a\\b", "café", "my book", "a\"b", "<a>",
    "book ", "book  ", " ", "a\tb", "book\t", "\t", "a\nb", "book\r\n",
    ["x"], [], 7, null, undefined, {},
];

const MANAGEABLE = [
    "book", "1", "caf%C3%A9", "a%20b", "100%", "...", "a..b", ".hidden", "a.b", "a:b", "a@b", "a+b=c&d", "[a]b",
];

const OPERATIONS = [
    ["deletes a document by id", true, useEntities, (api, name) => api.dropEntity("book", name), (name) => ["DELETE", `/api/book/${name}`]],
    ["deletes a document by type", true, useEntities, (api, name) => api.dropEntity(name, "1"), (name) => ["DELETE", `/api/${name}/1`]],
    ["deletes a type", true, useEntityTypeActions, (api, name) => api.dropEntityType(name), (name) => ["DELETE", `/api/${name}`]],
    ["creates a type", true, useEntityTypeActions, (api, name) => api.createEntityType(name), (name) => ["POST", `/api/${name}/create`]],
    ["updates a schema", true, useEntityTypeActions, (api, name) => api.updateEntitySchema(name, {}), (name) => ["PUT", `/api/${name}/schema`]],
    ["reads a schema", false, useEntityTypes, (api, name) => api.loadOne(name), (name) => ["GET", `/api/${name}/schema`]],
    ["lists the hooks of a type", false, useHooks, (api, name) => api.loadAllForEntity(name), (name) => ["GET", `/api/hook/${name}`]],
    ["reads a hook", false, useHooks, (api, name) => api.loadOne(name), (name) => ["GET", `/api/hook/id/${name}`]],
    ["creates a hook", true, useHooks, (api, name) => api.create(name, "post_read", "n"), (name) => ["POST", `/api/hook/${name}`]],
    ["updates a hook", true, useHooks, (api, name) => api.update({ id: name }), (name) => ["PUT", `/api/hook/id/${name}`]],
    ["refreshes a hook by id", false, useHooks, (api, name) => api.refreshSelected(name, "book"), (name) => ["GET", `/api/hook/id/${name}`]],
    ["refreshes a hook by type", false, useHooks, (api, name) => api.refreshSelected("h1", name), (name) => ["GET", `/api/hook/${name}`]],
];

function stubFetch() {
    const fetchMock = vi.fn(async () => new Response("{}", { status: 200 }));
    vi.stubGlobal("fetch", fetchMock);
    return fetchMock;
}

async function run(useSubject, operation, name) {
    const { result, unmount } = renderHook(() => useSubject(), { wrapper: ToastProvider });

    let failure;

    await act(async () => {
        try {
            await operation(result.current, name);
        } catch (error) {
            failure = error;
        }
    });

    return { failure, unmount };
}

describe.each(OPERATIONS)("the admin %s", (_, writes, useSubject, operation, expected) => {
    it.each(UNMANAGEABLE)("sends nothing and says so for the name %j", async (name) => {
        const fetchMock = stubFetch();

        const { failure } = await run(useSubject, operation, name);

        expect(failure instanceof UnmanageableNameError).toBe(writes);
        expect(fetchMock.mock.calls.map(([url]) => url)).toEqual([]);
        expect([...document.querySelectorAll(".toast-item")].map((toast) => toast.textContent)).toEqual([MESSAGE]);
    });

    it.each(MANAGEABLE)("sends the name %j unchanged", async (name) => {
        const fetchMock = stubFetch();
        const [method, path] = expected(name);

        const { failure } = await run(useSubject, operation, name);

        expect(failure).toBeUndefined();
        const sent = fetchMock.mock.calls.map(([url, options = {}]) => [options.method ?? "GET", url]);
        expect(sent).toContainEqual([method, `${window.location.origin}${path}`]);
        expect(screen.queryByText(MESSAGE)).not.toBeInTheDocument();
    });
});

describe("the admin message about a name it cannot manage", () => {
    it("stays for eight seconds", async () => {
        vi.useFakeTimers();
        try {
            stubFetch();
            await run(useEntityTypeActions, (api) => api.dropEntityType("book#x"));

            await act(() => vi.advanceTimersByTimeAsync(7999));
            expect(screen.getByText(MESSAGE)).toBeInTheDocument();

            await act(() => vi.advanceTimersByTimeAsync(1));
            expect(screen.queryByText(MESSAGE)).not.toBeInTheDocument();
        } finally {
            vi.useRealTimers();
        }
    });
});

describe("the admin schema panel", () => {
    it("shows no schema of another type after a name it cannot manage", async () => {
        const user = userEvent.setup();
        const types = ["articles", "book#x"].map((id) => JSON.stringify({ id, _manual: true }));
        const fetchMock = mockApi({
            "GET /api/entity/types": { entities: types },
            "GET /api/articles/schema": { id: "articles", _manual: true, fields: {} },
        });
        renderWithProviders(<EntityTypesList />);
        await screen.findByRole("button", { name: "Drop Entity Type" });

        await user.click(screen.getByText("book#x"));

        expect(await screen.findByText(MESSAGE)).toBeInTheDocument();
        expect(screen.queryByRole("button", { name: "Drop Entity Type" })).not.toBeInTheDocument();
        expect(fetchMock).toHaveBeenCalledTimes(2);
    });
});
