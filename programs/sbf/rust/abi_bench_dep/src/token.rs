//! A `TransferChecked` that does about the work of SPL Token's: it validates
//! both token accounts, the mint and its decimals, and the owner's signature,
//! then moves the amount. Accounts are read in place with p-token's
//! `pinocchio-token-interface`.

use {
    crate::{AbiAccount, read_u64},
    core::mem::size_of,
    pinocchio_token_interface::state::{
        Transmutable, account::Account, account_state::AccountState, load, load_mut,
        load_mut_unchecked, mint::Mint,
    },
    solana_address::Address,
    solana_program_error::{ProgramError, ProgramResult},
};

pub const TRANSFER_CHECKED_DISCRIMINATOR: u8 = 12;

pub const ACCOUNT_LEN: usize = Account::LEN;
const MINT_LEN: usize = Mint::LEN;

fn token_account(bytes: &[u8]) -> Result<&Account, ProgramError> {
    // Safety: `Account` is valid for any bit pattern of its length, which
    // `load` checks.
    unsafe { load::<Account>(bytes) }.map_err(|_| ProgramError::InvalidAccountData)
}

fn token_account_mut(bytes: &mut [u8]) -> Result<&mut Account, ProgramError> {
    // Safety: as in `token_account`.
    unsafe { load_mut::<Account>(bytes) }.map_err(|_| ProgramError::InvalidAccountData)
}

fn mint(bytes: &[u8]) -> Result<&Mint, ProgramError> {
    // Safety: `Mint` is valid for any bit pattern of its length, which `load`
    // checks.
    unsafe { load::<Mint>(bytes) }.map_err(|_| ProgramError::InvalidAccountData)
}

#[inline(always)]
pub(crate) fn transfer_checked_data(amount: u64, decimals: u8) -> [u8; 10] {
    let mut data = [0; 10];
    let [discriminator, amount_bytes @ .., decimals_byte] = &mut data;
    *discriminator = TRANSFER_CHECKED_DISCRIMINATOR;
    *amount_bytes = amount.to_le_bytes();
    *decimals_byte = decimals;
    data
}

#[inline(always)]
pub(crate) fn process_transfer_checked<A: AbiAccount>(
    accounts: &[A],
    payload: &[u8],
) -> ProgramResult {
    let amount = read_u64(payload, 0)?;
    let decimals = *payload
        .get(size_of::<u64>())
        .ok_or(ProgramError::InvalidInstructionData)?;

    let [source_info, mint_info, destination_info, authority_info, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };

    // Safety: no mutable reference to account data is alive.
    if decimals != mint(unsafe { mint_info.data() })?.decimals {
        return Err(ProgramError::InvalidArgument);
    }

    if source_info.is_same_account(destination_info) {
        return Err(ProgramError::InvalidArgument);
    }
    // Safety: the source and destination are different accounts, and these
    // are the only references to their data.
    let (source, destination) = unsafe {
        (
            token_account_mut(source_info.data_mut())?,
            token_account_mut(destination_info.data_mut())?,
        )
    };

    let is_frozen = |account: &Account| {
        account
            .is_frozen()
            .map_err(|_| ProgramError::InvalidAccountData)
    };
    if is_frozen(source)?
        || is_frozen(destination)?
        || source.mint != destination.mint
        || source.mint != *mint_info.address().as_array()
    {
        return Err(ProgramError::InvalidAccountData);
    }
    if source.owner != *authority_info.address().as_array() || !authority_info.is_signer() {
        return Err(ProgramError::MissingRequiredSignature);
    }

    let source_amount = source
        .amount()
        .checked_sub(amount)
        .ok_or(ProgramError::InsufficientFunds)?;
    let destination_amount = destination
        .amount()
        .checked_add(amount)
        .ok_or(ProgramError::ArithmeticOverflow)?;
    source.set_amount(source_amount);
    destination.set_amount(destination_amount);
    Ok(())
}

pub fn pack_account(mint: &Address, owner: &Address, amount: u64) -> [u8; ACCOUNT_LEN] {
    let mut data = [0; ACCOUNT_LEN];
    // Safety: `Account` is valid for any bit pattern of `ACCOUNT_LEN` bytes.
    let account = unsafe { load_mut_unchecked::<Account>(&mut data) }.expect("the length matches");
    account.mint = mint.to_bytes();
    account.owner = owner.to_bytes();
    account.set_amount(amount);
    account.set_account_state(AccountState::Initialized);
    data
}

pub fn pack_mint(decimals: u8) -> [u8; MINT_LEN] {
    let mut data = [0; MINT_LEN];
    // Safety: `Mint` is valid for any bit pattern of `MINT_LEN` bytes.
    let mint = unsafe { load_mut_unchecked::<Mint>(&mut data) }.expect("the length matches");
    mint.decimals = decimals;
    mint.set_initialized();
    data
}

pub fn unpack_amount(data: &[u8]) -> Result<u64, ProgramError> {
    token_account(data).map(Account::amount)
}

pub(crate) fn unpack_decimals(data: &[u8]) -> Result<u8, ProgramError> {
    mint(data).map(|mint| mint.decimals)
}

#[cfg(test)]
pub(crate) mod tests {
    extern crate std;

    use {
        super::*,
        crate::test_utils::{TestAccount, unique_address},
        std::{vec, vec::Vec},
    };

    pub(crate) const DECIMALS: u8 = 6;

    pub(crate) fn mint_data(decimals: u8) -> Vec<u8> {
        pack_mint(decimals).to_vec()
    }

    pub(crate) fn token_account_data(mint: &Address, owner: &Address, amount: u64) -> Vec<u8> {
        pack_account(mint, owner, amount).to_vec()
    }

    pub(crate) fn token_amount(account: &TestAccount) -> u64 {
        unpack_amount(&account.data_vec()).unwrap()
    }

    struct Fixture {
        mint: TestAccount,
        source: TestAccount,
        destination: TestAccount,
        authority: TestAccount,
    }

    fn fixture(source_amount: u64) -> Fixture {
        let program_id = unique_address();
        let authority = TestAccount::new(Address::default(), vec![])
            .signer()
            .readonly();
        let mint = TestAccount::new(program_id, mint_data(DECIMALS)).readonly();
        let source = TestAccount::new(
            program_id,
            token_account_data(mint.address(), authority.address(), source_amount),
        );
        let destination = TestAccount::new(
            program_id,
            token_account_data(mint.address(), &unique_address(), 0),
        );
        Fixture {
            mint,
            source,
            destination,
            authority,
        }
    }

    fn transfer_checked(fixture: &Fixture, amount: u64, decimals: u8) -> ProgramResult {
        let accounts = [
            fixture.source.clone(),
            fixture.mint.clone(),
            fixture.destination.clone(),
            fixture.authority.clone(),
        ];
        let mut payload = amount.to_le_bytes().to_vec();
        payload.push(decimals);
        process_transfer_checked(&accounts, &payload)
    }

    #[test]
    fn test_transfer_checked() {
        // Fail - insufficient funds.
        {
            let fixture = fixture(10);
            assert_eq!(
                transfer_checked(&fixture, 11, DECIMALS),
                Err(ProgramError::InsufficientFunds)
            );
            assert_eq!(token_amount(&fixture.source), 10);
        }

        // Fail - decimals mismatch.
        {
            let fixture = fixture(10);
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS + 1),
                Err(ProgramError::InvalidArgument)
            );
        }

        // Fail - missing authority signature.
        {
            let mut fixture = fixture(10);
            fixture.authority.is_signer = false;
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS),
                Err(ProgramError::MissingRequiredSignature)
            );
        }

        // Fail - wrong authority.
        {
            let mut fixture = fixture(10);
            fixture.authority = TestAccount::new(Address::default(), vec![]).signer();
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS),
                Err(ProgramError::MissingRequiredSignature)
            );
        }

        // Fail - frozen source.
        {
            let fixture = fixture(10);
            // Safety: no other reference to the account data is alive.
            token_account_mut(unsafe { fixture.source.data_mut() })
                .unwrap()
                .set_account_state(AccountState::Frozen);
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS),
                Err(ProgramError::InvalidAccountData)
            );
        }

        // Fail - mint mismatch.
        {
            let mut fixture = fixture(10);
            fixture.mint = TestAccount::new(Address::default(), mint_data(DECIMALS));
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS),
                Err(ProgramError::InvalidAccountData)
            );
        }

        // Fail - self transfer.
        {
            let mut fixture = fixture(10);
            fixture.destination = fixture.source.clone();
            assert_eq!(
                transfer_checked(&fixture, 1, DECIMALS),
                Err(ProgramError::InvalidArgument)
            );
        }

        // Success
        {
            let fixture = fixture(10);
            assert_eq!(transfer_checked(&fixture, 4, DECIMALS), Ok(()));
            assert_eq!(token_amount(&fixture.source), 6);
            assert_eq!(token_amount(&fixture.destination), 4);
        }
    }
}
