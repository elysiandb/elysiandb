import { screen, waitFor, within } from "@testing-library/react";
import userEvent from "@testing-library/user-event";
import { describe, expect, it, vi } from "vitest";
import ACLList from "../../src/pages/ACLList.jsx";
import UsersList from "../../src/pages/UsersList.jsx";
import { translate } from "../../src/i18n/translate.js";
import { mockApi, renderWithProviders } from "../helpers.jsx";

const ACCOUNTS = [
    { name: "bob#1", beside: [], segment: "bob%231" },
    { name: "bob?x", beside: [], segment: "bob%3Fx" },
    { name: "bob\\1", beside: [], segment: "bob%5C1" },
    { name: "bob%41", beside: [], segment: "bob%2541" },
    { name: "bob\u00e9", beside: [], segment: "bob%C3%A9" },
    { name: "bob%231", beside: ["bob#1"], segment: "bob%25231" },
    { name: "bob%23", beside: [], segment: "bob%2523" },
    { name: "bob%23", beside: ["bob#"], segment: "bob%2523" },
];

const HELD_TWICE = [
    { name: "bob#1", beside: ["bob%231"], segment: "bob%231", spelled: "%62%6F%62%23%31" },
    { name: "bob#", beside: ["bob%23"], segment: "bob%23", spelled: "%62%6F%62%23" },
];

const CONFLICT = () => new Response(
    JSON.stringify({ error: "an account is named exactly \"x\": write % as %25 in the path to select it" }),
    { status: 409 }
);

function routes({ name, beside, segment }, answers = {}) {
    return {
        "GET /api/security/user": {
            users: [name, ...beside, "bob"].map((username) => ({ username, role: "user" })),
        },
        "GET /api/entity/types/name": { entities: ["articles"] },
        [`GET /api/acl/${segment}`]: [{ entity: "articles", permissions: { read: true, create: false } }],
        [`PUT /api/acl/${segment}/articles`]: {},
        [`PUT /api/acl/${segment}/articles/default`]: {},
        [`PUT /api/security/user/${segment}/password`]: {},
        [`PUT /api/security/user/${segment}/role`]: {},
        [`DELETE /api/security/user/${segment}`]: {},
        ...answers,
    };
}

const requests = (fetchMock) => fetchMock.mock.calls.map(
    ([url, options]) => [options.method, url.slice(window.location.origin.length)]
);
const writes = (fetchMock) => requests(fetchMock).filter(([method]) => method !== "GET");
const rightsReads = (fetchMock) => requests(fetchMock)
    .filter(([method, address]) => method === "GET" && address.startsWith("/api/acl/"));

async function rowOf(name) {
    return within((await screen.findByRole("cell", { name })).closest("tr"));
}

const BUTTONS = [
    {
        button: "delete",
        page: UsersList,
        request: (segment) => ["DELETE", `/api/security/user/${segment}`],
        success: () => "User successfully deleted",
        press: async (user, name) => {
            vi.spyOn(window, "confirm").mockReturnValue(true);
            await user.click((await rowOf(name)).getByRole("button", { name: "Delete" }));
        },
    },
    {
        button: "password",
        page: UsersList,
        request: (segment) => ["PUT", `/api/security/user/${segment}/password`],
        success: () => "User's password successfully modified",
        press: async (user, name) => {
            await user.click((await rowOf(name)).getByRole("button", { name: "Change password" }));
            const dialog = await screen.findByRole("dialog");
            await user.type(dialog.querySelector("input[type=password]"), "new-secret");
            await user.click(within(dialog).getByRole("button", { name: "Save" }));
        },
    },
    {
        button: "role",
        page: UsersList,
        request: (segment) => ["PUT", `/api/security/user/${segment}/role`],
        success: () => "User's role successfully modified",
        press: async (user, name) => {
            await user.selectOptions((await rowOf(name)).getByRole("combobox"), "admin");
        },
    },
    {
        button: "save the rights",
        page: ACLList,
        request: (segment) => ["PUT", `/api/acl/${segment}/articles`],
        success: (name) => translate("en", "acl.updated", { username: name, count: 1 }),
        press: async (user) => {
            const [, create] = await screen.findAllByRole("checkbox");
            await user.click(create);
            await user.click(screen.getByRole("button", { name: "Update ACLs" }));
        },
    },
    {
        button: "restore the rights",
        page: ACLList,
        request: (segment) => ["PUT", `/api/acl/${segment}/articles/default`],
        success: (name) => translate("en", "acl.restored", { username: name }),
        press: async (user) => {
            vi.spyOn(window, "confirm").mockReturnValue(true);
            await screen.findAllByRole("checkbox");
            await user.click(screen.getByRole("button", { name: "Restore defaults" }));
        },
    },
];

describe.each(ACCOUNTS)("the account $name beside $beside", (account) => {
    it.each(BUTTONS)("is the one reached by: $button", async ({ page: Page, press, request, success }) => {
        const user = userEvent.setup();
        const fetchMock = mockApi(routes(account));
        renderWithProviders(<Page />);

        await press(user, account.name);

        expect(await screen.findByText(success(account.name))).toBeInTheDocument();
        expect(writes(fetchMock)).toEqual([request(account.segment)]);
    });

    it("is the one whose rights are read", async () => {
        const fetchMock = mockApi(routes(account));
        renderWithProviders(<ACLList />);

        await screen.findAllByRole("checkbox");

        expect(rightsReads(fetchMock)).toEqual([["GET", `/api/acl/${account.segment}`]]);
    });
});

describe.each(HELD_TWICE)("the account $name whose address also names $beside", (account) => {
    const message = translate("en", "users.ambiguousAccount", { account: account.spelled });

    it.each(BUTTONS)("is refused and says what to do instead: $button", async ({ page: Page, press, request }) => {
        const user = userEvent.setup();
        const [method, address] = request(account.segment);
        const fetchMock = mockApi(routes(account, { [`${method} ${address}`]: CONFLICT }));
        renderWithProviders(<Page />);

        await press(user, account.name);

        expect(await screen.findByText(message)).toBeInTheDocument();
        expect(writes(fetchMock)).toEqual([[method, address]]);
    });

    it("has its rights refused at loading", async () => {
        const fetchMock = mockApi(routes(account, { [`GET /api/acl/${account.segment}`]: CONFLICT }));
        renderWithProviders(<ACLList />);

        expect(await screen.findByText(message)).toBeInTheDocument();
        expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
        expect(writes(fetchMock)).toEqual([]);
    });
});

const UNREACHABLE = [
    { name: "a b", twin: "a%20b", message: "users.spacedAccount" },
    { name: "a/b", twin: "a%2Fb", message: "users.unmanageableAccount" },
];

describe.each(UNREACHABLE)("the account $name beside $twin, which its encoded name spells", ({ name, twin, message }) => {
    const refusal = translate("en", message);
    const listed = {
        "GET /api/security/user": { users: [name, twin].map((username) => ({ username, role: "user" })) },
        "GET /api/entity/types/name": { entities: ["articles"] },
    };
    const accountRequests = (fetchMock) => requests(fetchMock)
        .filter(([, address]) => address.startsWith("/api/acl/") || address.startsWith("/api/security/user/"));

    it.each(BUTTONS.filter(({ page }) => page === UsersList))("sends nothing and says so: $button", async ({ press }) => {
        const user = userEvent.setup();
        const fetchMock = mockApi(listed);
        renderWithProviders(<UsersList />);

        await press(user, name);

        expect(await screen.findByText(refusal)).toBeInTheDocument();
        expect(accountRequests(fetchMock)).toEqual([]);
    });

    it("has no rights read and none to save", async () => {
        const fetchMock = mockApi(listed);
        renderWithProviders(<ACLList />);

        expect(await screen.findByText(refusal)).toBeInTheDocument();
        expect(screen.queryByRole("checkbox")).not.toBeInTheDocument();
        expect(screen.getByRole("button", { name: "Update ACLs" })).toBeDisabled();
        expect(accountRequests(fetchMock)).toEqual([]);
    });

    it("has no rights restored and says so", async () => {
        const user = userEvent.setup();
        vi.spyOn(window, "confirm").mockReturnValue(true);
        const fetchMock = mockApi(listed);
        renderWithProviders(<ACLList />);
        await screen.findByText(refusal);

        await user.click(screen.getByRole("button", { name: "Restore defaults" }));

        await waitFor(() => expect(screen.getAllByText(refusal)).toHaveLength(2));
        expect(accountRequests(fetchMock)).toEqual([]);
    });
});
