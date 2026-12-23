import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import ACLList from "../../src/pages/ACLList.jsx";
import UsersList from "../../src/pages/UsersList.jsx";
import en from "../../src/i18n/locales/en.json";
import { translate } from "../../src/i18n/translate.js";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const ROUTES = {
    "GET /api/security/user": { users: [{ username: "alice", role: "user" }] },
    "GET /api/entity/types/name": { entities: ["articles", "my notes", "comments"] },
    "GET /api/acl/alice": [
        { entity: "articles", permissions: { read: true } },
        { entity: "my notes", permissions: { read: true } },
        { entity: "comments", permissions: { read: true } },
    ],
    "PUT /api/acl/alice/articles": {},
    "PUT /api/acl/alice/comments": {},
    "PUT /api/acl/alice/articles/default": {},
    "PUT /api/acl/alice/comments/default": {},
};

const REFUSED_TYPES = translate("en", "acl.refusedTypes", { username: "alice", account: "alice", types: "my notes" });

const writes = (fetchMock) => fetchMock.mock.calls
    .filter(([, options]) => options.method !== "GET")
    .map(([url]) => url.slice(window.location.origin.length));

describe("a refused type on the rights page", () => {
    it("is skipped by the restoration, which goes on and says so", async () => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        const fetchMock = mockApi(ROUTES);
        renderWithProviders(<ACLList />);
        await screen.findAllByRole("checkbox");

        await user.click(screen.getByRole("button", { name: en.acl.restore }));

        expect(await screen.findByText(REFUSED_TYPES)).toBeInTheDocument();
        expect(writes(fetchMock)).toEqual([
            "/api/acl/alice/articles/default",
            "/api/acl/alice/comments/default",
        ]);
        expect(screen.queryByText(translate("en", "acl.restored", { username: "alice" }))).not.toBeInTheDocument();
    });

    it("is still named when a later type is answered with an error", async () => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        mockApi({ ...ROUTES, "PUT /api/acl/alice/comments/default": new Response(null, { status: 409 }) });
        renderWithProviders(<ACLList />);
        await screen.findAllByRole("checkbox");

        await user.click(screen.getByRole("button", { name: en.acl.restore }));

        expect(await screen.findByText("Failed to restore default ACLs for \"alice\"")).toBeInTheDocument();
        expect(screen.getByText(REFUSED_TYPES)).toBeInTheDocument();
    });

    it("is skipped by the update, which goes on and says so", async () => {
        const user = userEvent.setup();
        const fetchMock = mockApi(ROUTES);
        renderWithProviders(<ACLList />);
        for (const checkbox of await screen.findAllByRole("checkbox")) {
            await user.click(checkbox);
        }

        await user.click(screen.getByRole("button", { name: en.acl.update }));

        expect(await screen.findByText(REFUSED_TYPES)).toBeInTheDocument();
        expect(writes(fetchMock)).toEqual(["/api/acl/alice/articles", "/api/acl/alice/comments"]);
    });
});

describe("a server refusal on the rights page", () => {
    it.each([404, 409])("is shown when the rights cannot be loaded (%i)", async (status) => {
        mockApi({ ...ROUTES, "GET /api/acl/alice": new Response(null, { status }) });
        renderWithProviders(<ACLList />);

        expect(await screen.findByText("Failed to load ACLs for \"alice\"")).toBeInTheDocument();
    });

    it.each([404, 409])("is shown when the restoration fails (%i)", async (status) => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        mockApi({ ...ROUTES, "PUT /api/acl/alice/articles/default": new Response(null, { status }) });
        renderWithProviders(<ACLList />);
        await screen.findAllByRole("checkbox");

        await user.click(screen.getByRole("button", { name: en.acl.restore }));

        expect(await screen.findByText("Failed to restore default ACLs for \"alice\"")).toBeInTheDocument();
    });
});

describe("a server refusal on the users page", () => {
    it.each([404, 409])("is shown when a deletion fails (%i)", async (status) => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        mockApi({ ...ROUTES, "DELETE /api/security/user/alice": new Response(null, { status }) });
        renderWithProviders(<UsersList />);
        const row = (await screen.findByRole("cell", { name: "alice" })).closest("tr");

        await user.click(within(row).getByRole("button", { name: "Delete" }));

        expect(await screen.findByText("Failed to delete user")).toBeInTheDocument();
    });

    it.each([404, 409])("is shown when a password change fails (%i)", async (status) => {
        const user = userEvent.setup();
        mockApi({ ...ROUTES, "PUT /api/security/user/alice/password": new Response(null, { status }) });
        renderWithProviders(<UsersList />);
        const row = (await screen.findByRole("cell", { name: "alice" })).closest("tr");

        await user.click(within(row).getByRole("button", { name: "Change password" }));
        const dialog = await screen.findByRole("dialog");
        await user.type(dialog.querySelector("input[type=password]"), "new-secret");
        await user.click(within(dialog).getByRole("button", { name: "Save" }));

        expect(await screen.findByText("Failed to change user's password")).toBeInTheDocument();
    });
});

describe("an account name that no address can hold", () => {
    const routes = { ...ROUTES, "GET /api/security/user": { users: [{ username: "..", role: "user" }] } };

    it("is not deleted, and the page says what to do instead", async () => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        const fetchMock = mockApi(routes);
        renderWithProviders(<UsersList />);
        const row = (await screen.findByRole("cell", { name: ".." })).closest("tr");

        await user.click(within(row).getByRole("button", { name: "Delete" }));

        expect(await screen.findByText(en.users.unmanageableAccount)).toBeInTheDocument();
        expect(writes(fetchMock)).toEqual([]);
    });

    it("has no rights read, and the page says what to do instead", async () => {
        const fetchMock = mockApi(routes);
        renderWithProviders(<ACLList />);

        expect(await screen.findByText(en.users.unmanageableAccount)).toBeInTheDocument();
        await waitFor(() => expect(fetchMock.mock.calls.filter(([url]) => url.includes("/api/acl"))).toEqual([]));
    });
});
