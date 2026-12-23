import { create } from "zustand";
import { combine, persist } from "zustand/middleware";
import { Account } from "./Account.ts";

export const useAccountStore = create(
  persist(
    combine(
      {
        account: null as undefined | null | Account,
        logoutNotSaved: false,
      },
      (set) => ({
        setAccount: (account: Account | null) => set({ account }),
        setLogoutNotSaved: (logoutNotSaved: boolean) => set({ logoutNotSaved }),
      })
    ),
    { name: "account", partialize: (state) => ({ account: state.account }) }
  )
);
