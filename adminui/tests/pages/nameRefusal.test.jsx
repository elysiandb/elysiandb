import { act, renderHook, screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import EntityType from "../../src/components/entity/EntityType.jsx";
import { ToastProvider } from "../../src/components/notification/ToastProvider.jsx";
import { useHooks } from "../../src/hooks/hook/useHooks.js";
import EntityTypesList from "../../src/pages/EntityTypesList.jsx";
import HooksList from "../../src/pages/HooksList.jsx";
import { UnmanageableNameError } from "../../src/utils/address.js";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const refusal = vi.hoisted(() => ({ forced: false }));

vi.mock("../../src/utils/address.js", async (importOriginal) => {
    const original = await importOriginal();
    return {
        ...original,
        apiAddress: (...parts) => {
            if (refusal.forced) {
                throw new original.UnmanageableNameError();
            }
            return original.apiAddress(...parts);
        },
    };
});

vi.mock("../../src/components/hook/ScriptEditor.jsx", () => ({
    default: () => <textarea aria-label="script-editor" />,
}));

const MESSAGE = "This name cannot be managed from the interface: nothing was changed. The documentation explains this limit.";

const HOOK = { id: "h1", entity: "articles", name: "enrich", event: "post_read", priority: 5, script: "" };

const types = (...ids) => ({ entities: ids.map((id) => JSON.stringify({ id, _manual: true })) });

const schema = (id) => ({ id, _manual: true, fields: {} });

function deferred() {
    let resolve;
    const promise = new Promise((done) => {
        resolve = done;
    });
    return { promise, resolve: (body) => resolve(new Response(JSON.stringify(body), { status: 200 })) };
}

const sent = (fetchMock, method) => fetchMock.mock.calls
    .filter(([, options = {}]) => options.method === method)
    .map(([url]) => new URL(url).pathname);

const dropButton = () => screen.queryByRole("button", { name: "Drop Entity Type" });

describe("the schema page", () => {
    it("creates the type without the space typed after its name", async () => {
        const user = userEvent.setup();
        const fetchMock = mockApi({
            "GET /api/entity/types": types("articles"),
            "GET /api/articles/schema": schema("articles"),
            "POST /api/book/create": schema("book"),
        });
        const { container } = renderWithProviders(<EntityTypesList />);
        await screen.findByRole("button", { name: "Drop Entity Type" });
        await user.click(container.querySelector(".create-entity-type-button"));
        const dialog = await screen.findByRole("dialog");

        await user.type(within(dialog).getByPlaceholderText("Entity name"), "book ");
        await user.click(within(dialog).getByRole("button", { name: "Create" }));

        await waitFor(() => expect(screen.queryByRole("dialog")).not.toBeInTheDocument());
        expect(sent(fetchMock, "POST")).toEqual(["/api/book/create"]);
    });

    it("does not report a drop as done after a refusal", async () => {
        const user = userEvent.setup();
        const onDropSuccess = vi.fn();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        const fetchMock = mockApi({ "GET /api/articles/schema": schema("articles") });
        renderWithProviders(<EntityType entityType="articles" onDropSuccess={onDropSuccess} />);
        const button = await screen.findByRole("button", { name: "Drop Entity Type" });

        refusal.forced = true;
        try {
            await user.click(button);
        } finally {
            refusal.forced = false;
        }

        expect(await screen.findByText(MESSAGE)).toBeInTheDocument();
        expect(onDropSuccess).not.toHaveBeenCalled();
        expect(sent(fetchMock, "DELETE")).toEqual([]);
    });

    it("shows no panel of the previous type when the next schema is not found", async () => {
        const user = userEvent.setup();
        mockApi({ "GET /api/entity/types": types("articles", "gone"), "GET /api/articles/schema": schema("articles") });
        renderWithProviders(<EntityTypesList />);
        await screen.findByRole("button", { name: "Drop Entity Type" });

        await user.click(screen.getByText("gone"));

        expect(dropButton()).not.toBeInTheDocument();
    });

    it("ignores a schema that arrives after a refusal", async () => {
        const user = userEvent.setup();
        const slow = deferred();
        mockApi({ "GET /api/entity/types": types("articles", "book#x"), "GET /api/articles/schema": () => null });
        const answer = globalThis.fetch;
        vi.stubGlobal("fetch", vi.fn((url, options) => url.endsWith("/api/articles/schema") ? slow.promise : answer(url, options)));
        renderWithProviders(<EntityTypesList />);

        await user.click(await screen.findByText("book#x"));
        await act(async () => slow.resolve(schema("articles")));

        expect(screen.getByText(MESSAGE)).toBeInTheDocument();
        expect(dropButton()).not.toBeInTheDocument();
    });

    it("keeps the panel of the last chosen type when an earlier schema arrives late", async () => {
        const user = userEvent.setup();
        const slow = deferred();
        mockApi({ "GET /api/entity/types": types("articles", "books"), "GET /api/books/schema": schema("books") });
        const answer = globalThis.fetch;
        vi.stubGlobal("fetch", vi.fn((url, options) => url.endsWith("/api/articles/schema") ? slow.promise : answer(url, options)));
        renderWithProviders(<EntityTypesList />);

        await user.click(await screen.findByText("books"));
        await screen.findByText("books (manual)");
        await act(async () => slow.resolve(schema("articles")));

        expect(screen.getByText("books (manual)")).toBeInTheDocument();
        expect(dropButton()).toBeInTheDocument();
    });
});

describe("the hooks page", () => {
    it("shows no hook of the previous type and keeps the create window open after a refusal", async () => {
        const user = userEvent.setup();
        const fetchMock = mockApi({
            "GET /api/entity/types": types("articles", "book#x"),
            "GET /api/hook/articles": [HOOK],
            "GET /api/hook/id/h1": HOOK,
        });
        const { container } = renderWithProviders(<HooksList />);
        await user.click(await screen.findByText("5 - enrich"));
        await screen.findByLabelText("script-editor");

        await user.click(screen.getByText("book#x"));

        expect(await screen.findByText(MESSAGE)).toBeInTheDocument();
        expect(screen.queryByText("5 - enrich")).not.toBeInTheDocument();
        expect(screen.queryByLabelText("script-editor")).not.toBeInTheDocument();

        await user.click(container.querySelector(".create-entity-type-button"));
        const dialog = await screen.findByRole("dialog");
        await user.type(within(dialog).getByRole("textbox"), "n");
        await user.click(within(dialog).getByRole("button", { name: "Save" }));

        expect(screen.getByRole("dialog")).toBeInTheDocument();
        expect(sent(fetchMock, "POST")).toEqual([]);
    });
});

describe("the hooks requests", () => {
    function pending() {
        const answers = [];
        vi.stubGlobal("fetch", vi.fn(() => {
            const answer = deferred();
            answers.push(answer);
            return answer.promise;
        }));
        return answers;
    }

    const render = () => renderHook(() => useHooks(), { wrapper: ToastProvider }).result;

    it.each([
        ["list", (api, name) => api.loadAllForEntity(name)],
        ["hook", (api, name) => api.loadOne(name)],
    ])("keep the %s asked for last", async (field, load) => {
        const answers = pending();
        const result = render();

        act(() => {
            load(result.current, "first");
            load(result.current, "second");
        });
        await act(async () => answers[0].resolve(["first"]));

        expect(result.current.loading).toBe(true);

        await act(async () => answers[1].resolve(["second"]));
        expect(result.current[field]).toEqual(["second"]);
        expect(result.current.loading).toBe(false);
    });

    it.each([
        ["list", (api, name) => api.loadAllForEntity(name)],
        ["hook", (api, name) => api.loadOne(name)],
    ])("ignore an earlier %s that arrives after the last one", async (field, load) => {
        const answers = pending();
        const result = render();

        act(() => {
            load(result.current, "first");
            load(result.current, "second");
        });
        await act(async () => answers[1].resolve(["second"]));
        await act(async () => answers[0].resolve(["first"]));

        expect(result.current[field]).toEqual(["second"]);
    });

    it("ignore every earlier answer after a refusal", async () => {
        const answers = pending();
        const result = render();

        act(() => {
            result.current.loadAllForEntity("articles");
            result.current.loadOne("h1");
        });
        await act(async () => result.current.loadAllForEntity("book#x"));
        await act(async () => {
            answers[0].resolve([HOOK]);
            answers[1].resolve(HOOK);
        });

        expect(result.current.list).toEqual([]);
        expect(result.current.hook).toBeNull();
        expect(result.current.error).toBeInstanceOf(UnmanageableNameError);
        expect(result.current.loading).toBe(false);
    });
});
