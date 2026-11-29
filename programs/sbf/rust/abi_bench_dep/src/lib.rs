//! Code shared by the ABIv1 and ABIv2 benchmark programs.
//!
//! These programs exist only to be benchmarked and must never be deployed:
//! every role accepts every instruction, so a token or swap deployment also
//! exposes the unauthenticated [`stress`] workloads.

#![no_std]

pub mod router;
pub mod stress;
pub mod swap;
pub mod token;

use {
    solana_address::Address,
    solana_program_error::{ProgramError, ProgramResult},
};

pub struct CpiAccountMeta<'a, A> {
    pub account: &'a A,
    pub is_writable: bool,
    pub is_signer: bool,
}

impl<'a, A> CpiAccountMeta<'a, A> {
    pub const fn writable(account: &'a A) -> Self {
        Self {
            account,
            is_writable: true,
            is_signer: false,
        }
    }

    pub const fn readonly(account: &'a A) -> Self {
        Self {
            account,
            is_writable: false,
            is_signer: false,
        }
    }

    pub const fn readonly_signer(account: &'a A) -> Self {
        Self {
            account,
            is_writable: false,
            is_signer: true,
        }
    }
}

/// Implementations are thin `#[inline(always)]` wrappers over the ABI's native
/// accessors, so the shared code compiles as if written against that ABI.
pub trait AbiAccount: Sized {
    fn address(&self) -> &Address;

    fn owner(&self) -> &Address;

    fn is_signer(&self) -> bool;

    fn is_writable(&self) -> bool;

    fn data_len(&self) -> usize;

    /// # Safety
    ///
    /// The caller must not hold a mutable reference to the same account data,
    /// including through a duplicate of this account.
    unsafe fn data(&self) -> &[u8];

    /// # Safety
    ///
    /// The caller must not hold any other reference to the same account data,
    /// including through a duplicate of this account, while the returned
    /// reference is alive.
    #[allow(clippy::mut_from_ref)]
    unsafe fn data_mut(&self) -> &mut [u8];

    fn is_same_account(&self, other: &Self) -> bool;

    /// Zero-fills any added bytes.
    fn resize(&self, new_len: usize) -> ProgramResult;

    /// Signs for the PDA of `signer_seeds` unless it is empty. No reference
    /// from [`AbiAccount::data`] or [`AbiAccount::data_mut`] may be alive
    /// across this call.
    fn invoke_signed<const ACCOUNTS: usize>(
        program: &Self,
        accounts: &[CpiAccountMeta<'_, Self>; ACCOUNTS],
        data: &[u8],
        signer_seeds: &[&[u8]],
    ) -> ProgramResult;
}

#[inline(always)]
pub fn process_instruction<A: AbiAccount>(
    program_id: &Address,
    accounts: &[A],
    instruction_data: &[u8],
) -> ProgramResult {
    // Fast path for token transfers, as in the p-token entrypoint.
    if let ([token::TRANSFER_CHECKED_DISCRIMINATOR, payload @ ..], Ok(accounts)) =
        (instruction_data, <&[A; 4]>::try_from(accounts))
    {
        return token::process_transfer_checked(accounts, payload);
    }

    let [discriminator, payload @ ..] = instruction_data else {
        return Err(ProgramError::InvalidInstructionData);
    };
    match *discriminator {
        swap::SWAP_DISCRIMINATOR => swap::process_swap(program_id, accounts, payload),
        token::TRANSFER_CHECKED_DISCRIMINATOR => token::process_transfer_checked(accounts, payload),
        router::ROUTE_DISCRIMINATOR => router::process_route(accounts, payload),
        stress::TOUCH_ACCOUNTS_DISCRIMINATOR => stress::process_touch_accounts(accounts, payload),
        stress::CHECKSUM_DISCRIMINATOR => stress::process_checksum(accounts, payload),
        _ => Err(ProgramError::InvalidInstructionData),
    }
}

#[inline(always)]
fn read_u64(bytes: &[u8], offset: usize) -> Result<u64, ProgramError> {
    bytes
        .get(offset..)
        .and_then(|rest| rest.first_chunk::<8>())
        .map(|chunk| u64::from_le_bytes(*chunk))
        .ok_or(ProgramError::InvalidInstructionData)
}

#[cfg(test)]
pub(crate) mod test_utils {
    extern crate std;

    use {
        super::{AbiAccount, CpiAccountMeta},
        core::{
            cell::{RefCell, UnsafeCell},
            sync::atomic::{AtomicU64, Ordering},
        },
        solana_address::Address,
        solana_program_error::ProgramResult,
        std::{rc::Rc, vec::Vec},
    };

    #[derive(Debug, Eq, PartialEq)]
    pub(crate) struct RecordedCpi {
        pub(crate) program: Address,
        pub(crate) accounts: Vec<(Address, bool, bool)>,
        pub(crate) data: Vec<u8>,
        pub(crate) signer_seeds: Vec<Vec<u8>>,
    }

    std::thread_local! {
        static RECORDED_CPIS: RefCell<Vec<RecordedCpi>> = const { RefCell::new(Vec::new()) };
    }

    pub(crate) fn take_recorded_cpis() -> Vec<RecordedCpi> {
        RECORDED_CPIS.take()
    }

    pub(crate) fn unique_address() -> Address {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        let mut bytes = [0u8; 32];
        bytes[..8].copy_from_slice(&NEXT.fetch_add(1, Ordering::Relaxed).to_le_bytes());
        Address::new_from_array(bytes)
    }

    /// Shared by duplicates of one account.
    pub(crate) struct AccountState {
        pub(crate) address: Address,
        pub(crate) owner: Address,
        pub(crate) data: UnsafeCell<Vec<u8>>,
    }

    #[derive(Clone)]
    pub(crate) struct TestAccount {
        pub(crate) state: Rc<AccountState>,
        pub(crate) is_signer: bool,
        pub(crate) is_writable: bool,
    }

    impl TestAccount {
        pub(crate) fn new(owner: Address, data: Vec<u8>) -> Self {
            Self::with_address(unique_address(), owner, data)
        }

        pub(crate) fn with_address(address: Address, owner: Address, data: Vec<u8>) -> Self {
            Self {
                state: Rc::new(AccountState {
                    address,
                    owner,
                    data: UnsafeCell::new(data),
                }),
                is_signer: false,
                is_writable: true,
            }
        }

        pub(crate) fn signer(mut self) -> Self {
            self.is_signer = true;
            self
        }

        pub(crate) fn readonly(mut self) -> Self {
            self.is_writable = false;
            self
        }

        pub(crate) fn data_vec(&self) -> Vec<u8> {
            // Safety: tests never hold a borrow across this call.
            unsafe { (*self.state.data.get()).clone() }
        }
    }

    impl AbiAccount for TestAccount {
        fn address(&self) -> &Address {
            &self.state.address
        }

        fn owner(&self) -> &Address {
            &self.state.owner
        }

        fn is_signer(&self) -> bool {
            self.is_signer
        }

        fn is_writable(&self) -> bool {
            self.is_writable
        }

        fn data_len(&self) -> usize {
            // Safety: tests never hold a mutable borrow across this call.
            unsafe { (*self.state.data.get()).len() }
        }

        unsafe fn data(&self) -> &[u8] {
            // Safety: the caller upholds the aliasing rules of
            // `AbiAccount::data`.
            unsafe { &*self.state.data.get() }
        }

        unsafe fn data_mut(&self) -> &mut [u8] {
            // Safety: the caller upholds the aliasing rules of
            // `AbiAccount::data_mut`.
            unsafe { &mut *self.state.data.get() }
        }

        fn is_same_account(&self, other: &Self) -> bool {
            Rc::ptr_eq(&self.state, &other.state)
        }

        fn resize(&self, new_len: usize) -> ProgramResult {
            // Safety: tests never hold a borrow across this call.
            unsafe { (*self.state.data.get()).resize(new_len, 0) };
            Ok(())
        }

        fn invoke_signed<const ACCOUNTS: usize>(
            program: &Self,
            accounts: &[CpiAccountMeta<'_, Self>; ACCOUNTS],
            data: &[u8],
            signer_seeds: &[&[u8]],
        ) -> ProgramResult {
            RECORDED_CPIS.with_borrow_mut(|cpis| {
                cpis.push(RecordedCpi {
                    program: *program.address(),
                    accounts: accounts
                        .iter()
                        .map(|meta| (*meta.account.address(), meta.is_writable, meta.is_signer))
                        .collect(),
                    data: data.to_vec(),
                    signer_seeds: signer_seeds.iter().map(|seed| seed.to_vec()).collect(),
                })
            });
            Ok(())
        }
    }
}
