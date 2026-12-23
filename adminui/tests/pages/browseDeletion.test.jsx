import { act, fireEvent, renderHook, screen } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import { ToastProvider } from "../../src/components/notification/ToastProvider.jsx";
import { useEntities } from "../../src/hooks/entity/useEntities.js";
import EntitiesBrowser from "../../src/pages/EntitiesBrowser.jsx";
import { renderWithProviders } from "../helpers.jsx";

const types = { entities: ["articles", "other"].map((id) => JSON.stringify({ id, _manual: false })) };

const documentOf = (type) => [{ id: "a1", title: `from ${type}` }];

const json = (body) => new Response(JSON.stringify(body), { status: 200 });

function server({ held = [] } = {}) {
    const waiting = [];
    const fetchMock = vi.fn(async (url, options = {}) => {
        const path = new URL(url).pathname;
        if (path === "/api/entity/types") {
            return json(types);
        }
        if (path !== "/api/query") {
            return json({});
        }
        const query = JSON.parse(options.body);
        const type = Object.entries(query).filter(([key]) => key.toLowerCase() === "entity").at(-1)[1];
        if (held.includes(query.limit)) {
            return new Promise((resolve) => waiting.push(() => resolve(json(documentOf(type)))));
        }
        return json(documentOf(type));
    });
    vi.stubGlobal("fetch", fetchMock);
    return { fetchMock, waiting };
}

const deletions = (fetchMock) => fetchMock.mock.calls
    .filter(([, options = {}]) => options.method === "DELETE")
    .map(([url]) => new URL(url).pathname);

async function open() {
    const user = userEvent.setup();
    vi.spyOn(window, "confirm").mockReturnValue(true);
    const view = renderWithProviders(<EntitiesBrowser />);
    await screen.findByText("Query");
    await user.click(screen.getByText("Query"));
    return { user, ...view };
}

const write = (container, query) => fireEvent.change(container.querySelector(".query-textarea"), {
    target: { value: JSON.stringify(query) },
});

const search = (user) => user.click(screen.getByRole("button", { name: "Search" }));

const remove = (user) => user.click(screen.getByRole("button", { name: "Delete" }));

describe("a deletion from the browse page", () => {
    it("targets the type of the query that was run", async () => {
        const { fetchMock } = server();
        const { user, container } = await open();
        write(container, { entity: "other", limit: 50 });
        await search(user);
        await screen.findByText(/from other/);

        await remove(user);

        expect(deletions(fetchMock)).toEqual(["/api/other/a1"]);
    });

    it("ignores a query that was changed and not run", async () => {
        const { fetchMock } = server();
        const { user, container } = await open();
        await screen.findByText(/from articles/);
        write(container, { entity: "other", limit: 50 });

        await remove(user);

        expect(deletions(fetchMock)).toEqual(["/api/articles/a1"]);
    });

    it.each([
        [{ Entity: "other" }],
        [{ entity: "articles", Entity: "other" }],
    ])("targets the type the server read in %j", async (query) => {
        const { fetchMock } = server();
        const { user, container } = await open();
        write(container, query);
        await search(user);
        await screen.findByText(/from other/);

        await remove(user);

        expect(deletions(fetchMock)).toEqual(["/api/other/a1"]);
    });

    it("targets the chosen tab when the previous one answers late", async () => {
        const { fetchMock, waiting } = server({ held: [1] });
        const { user, container } = await open();
        write(container, { entity: "articles", limit: 1 });
        await search(user);

        await user.click(screen.getByText("other", { selector: ".entity-list-item" }));
        await screen.findByText(/from other/);
        await act(async () => waiting[0]());

        expect(screen.queryByText(/from articles/)).not.toBeInTheDocument();
        await remove(user);
        expect(deletions(fetchMock)).toEqual(["/api/other/a1"]);
    });
});

describe("the listed documents", () => {
    it("keep the type of the last query when the answers arrive out of order", async () => {
        const { waiting } = server({ held: [1, 2] });
        const { result } = renderHook(() => useEntities(), { wrapper: ToastProvider });
        act(() => {
            result.current.loadAll({ entity: "articles", limit: 1 });
            result.current.loadAll({ entity: "other", limit: 2 });
        });

        await act(async () => waiting[1]());
        await act(async () => waiting[0]());

        expect(result.current.listType).toBe("other");
        expect(result.current.list).toEqual(documentOf("other"));
        expect(result.current.loading).toBe(false);
    });

    it("stay loading until the last query has answered", async () => {
        const { waiting } = server({ held: [1, 2] });
        const { result } = renderHook(() => useEntities(), { wrapper: ToastProvider });
        act(() => {
            result.current.loadAll({ entity: "articles", limit: 1 });
            result.current.loadAll({ entity: "other", limit: 2 });
        });

        await act(async () => waiting[0]());

        expect(result.current.loading).toBe(true);
        expect(result.current.list).toEqual([]);
    });
});
