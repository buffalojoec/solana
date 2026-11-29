//! Worst-case workloads. Touched accounts hold a marker in their first and
//! last byte and a `u64` counter at `COUNTER_OFFSET`, so every access can be
//! verified.

use {
    crate::AbiAccount,
    core::mem::size_of,
    solana_program_error::{ProgramError, ProgramResult},
};

pub const TOUCH_ACCOUNTS_DISCRIMINATOR: u8 = 201;
pub const CHECKSUM_DISCRIMINATOR: u8 = 202;

pub const ACCOUNT_MARKER: u8 = 0xab;

pub const COUNTER_OFFSET: usize = 8;

const MIN_TOUCHED_ACCOUNT_LEN: usize = COUNTER_OFFSET + size_of::<u64>() + 1;

pub const MAX_PERMITTED_DATA_INCREASE: usize = 10 * 1024;

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum TouchMode {
    Read = 0,
    ReadWritable = 1,
    Write = 2,
    Grow = 3,
}

impl TryFrom<u8> for TouchMode {
    type Error = ProgramError;

    fn try_from(mode: u8) -> Result<Self, Self::Error> {
        match mode {
            0 => Ok(Self::Read),
            1 => Ok(Self::ReadWritable),
            2 => Ok(Self::Write),
            3 => Ok(Self::Grow),
            _ => Err(ProgramError::InvalidInstructionData),
        }
    }
}

/// There is no authority check; the runtime only lets it modify accounts the
/// program owns.
pub(crate) fn process_touch_accounts<A: AbiAccount>(
    accounts: &[A],
    payload: &[u8],
) -> ProgramResult {
    let [mode, arguments @ ..] = payload else {
        return Err(ProgramError::InvalidInstructionData);
    };
    let mode = TouchMode::try_from(*mode)?;
    let growth = if mode == TouchMode::Grow {
        let growth = arguments
            .first_chunk::<4>()
            .map(|bytes| u32::from_le_bytes(*bytes) as usize)
            .ok_or(ProgramError::InvalidInstructionData)?;
        if growth == 0 || growth > MAX_PERMITTED_DATA_INCREASE {
            return Err(ProgramError::InvalidRealloc);
        }
        growth
    } else {
        0
    };

    for account in accounts {
        if mode != TouchMode::Read && !account.is_writable() {
            return Err(ProgramError::InvalidArgument);
        }
        check_markers(account)?;

        match mode {
            TouchMode::Read | TouchMode::ReadWritable => {}
            TouchMode::Write => {
                // Safety: no other reference to this account's data is alive.
                let counter = unsafe { account.data_mut() }
                    .get_mut(COUNTER_OFFSET..)
                    .and_then(|rest| rest.first_chunk_mut::<8>())
                    .ok_or(ProgramError::AccountDataTooSmall)?;
                let value = u64::from_le_bytes(*counter)
                    .checked_add(1)
                    .ok_or(ProgramError::ArithmeticOverflow)?;
                *counter = value.to_le_bytes();
            }
            TouchMode::Grow => {
                let new_len = account
                    .data_len()
                    .checked_add(growth)
                    .ok_or(ProgramError::ArithmeticOverflow)?;
                account.resize(new_len)?;
                // Safety: no other reference to this account's data is alive.
                let last = unsafe { account.data_mut() }
                    .last_mut()
                    .ok_or(ProgramError::AccountDataTooSmall)?;
                *last = ACCOUNT_MARKER;
            }
        }
    }
    Ok(())
}

fn check_markers<A: AbiAccount>(account: &A) -> ProgramResult {
    // Safety: no mutable reference to this account's data is alive.
    let data = unsafe { account.data() };
    if data.len() < MIN_TOUCHED_ACCOUNT_LEN
        || data.first() != Some(&ACCOUNT_MARKER)
        || data.last() != Some(&ACCOUNT_MARKER)
    {
        return Err(ProgramError::InvalidAccountData);
    }
    Ok(())
}

pub(crate) fn process_checksum<A: AbiAccount>(accounts: &[A], payload: &[u8]) -> ProgramResult {
    let [result, ..] = accounts else {
        return Err(ProgramError::NotEnoughAccountKeys);
    };
    if !result.is_writable() {
        return Err(ProgramError::InvalidArgument);
    }
    // Safety: no other reference to this account's data is alive.
    let output = unsafe { result.data_mut() }
        .first_chunk_mut::<8>()
        .ok_or(ProgramError::AccountDataTooSmall)?;
    *output = checksum(payload).to_le_bytes();
    Ok(())
}

fn checksum(payload: &[u8]) -> u64 {
    let (words, tail) = payload.as_chunks::<8>();
    let tail_sum = tail
        .iter()
        .fold(0u64, |sum, byte| sum.wrapping_add(u64::from(*byte)));
    words.iter().fold(tail_sum, |sum, word| {
        sum.wrapping_add(u64::from_le_bytes(*word))
    })
}

#[cfg(test)]
#[allow(clippy::arithmetic_side_effects)]
mod tests {
    extern crate std;

    use {
        super::*,
        crate::test_utils::TestAccount,
        core::slice,
        solana_address::Address,
        std::{vec, vec::Vec},
    };

    fn touched_account(len: usize) -> TestAccount {
        let mut data = vec![0; len];
        data[0] = ACCOUNT_MARKER;
        data[len - 1] = ACCOUNT_MARKER;
        TestAccount::new(Address::default(), data)
    }

    fn counter(account: &TestAccount) -> u64 {
        let data = account.data_vec();
        u64::from_le_bytes(data[COUNTER_OFFSET..COUNTER_OFFSET + 8].try_into().unwrap())
    }

    #[test]
    fn test_touch_accounts() {
        // Fail - unknown mode.
        assert_eq!(
            process_touch_accounts::<TestAccount>(&[], &[4]),
            Err(ProgramError::InvalidInstructionData)
        );

        // Fail - missing marker.
        {
            let account = TestAccount::new(Address::default(), vec![0; 32]);
            assert_eq!(
                process_touch_accounts(&[account], &[TouchMode::Read as u8]),
                Err(ProgramError::InvalidAccountData)
            );
        }

        // Fail - writable mode on a read-only account.
        {
            let account = touched_account(32).readonly();
            assert_eq!(
                process_touch_accounts(&[account], &[TouchMode::ReadWritable as u8]),
                Err(ProgramError::InvalidArgument)
            );
        }

        // Fail - growth beyond the permitted increase.
        {
            let mut payload: Vec<u8> = vec![TouchMode::Grow as u8];
            payload.extend_from_slice(&(MAX_PERMITTED_DATA_INCREASE as u32 + 1).to_le_bytes());
            assert_eq!(
                process_touch_accounts(&[touched_account(32)], &payload),
                Err(ProgramError::InvalidRealloc)
            );
        }

        // Success - read.
        {
            let account = touched_account(32).readonly();
            assert_eq!(
                process_touch_accounts(&[account], &[TouchMode::Read as u8]),
                Ok(())
            );
        }

        // Success - write increments the counter once per touch.
        {
            let account = touched_account(32);
            let accounts = [account.clone(), account.clone()];
            assert_eq!(
                process_touch_accounts(&accounts, &[TouchMode::Write as u8]),
                Ok(())
            );
            assert_eq!(counter(&account), 2);
        }

        // Success - grow.
        {
            let account = touched_account(32);
            let mut payload: Vec<u8> = vec![TouchMode::Grow as u8];
            payload.extend_from_slice(&16u32.to_le_bytes());
            assert_eq!(
                process_touch_accounts(slice::from_ref(&account), &payload),
                Ok(())
            );
            let data = account.data_vec();
            assert_eq!(data.len(), 48);
            assert_eq!(data[31], ACCOUNT_MARKER);
            assert_eq!(data[47], ACCOUNT_MARKER);
        }
    }

    #[test]
    fn test_checksum() {
        let mut payload = u64::MAX.to_le_bytes().to_vec();
        payload.extend_from_slice(&2u64.to_le_bytes());
        payload.push(7);

        // Fail - read-only result account.
        {
            let result = TestAccount::new(Address::default(), vec![0; 8]).readonly();
            assert_eq!(
                process_checksum(&[result], &payload),
                Err(ProgramError::InvalidArgument)
            );
        }

        // Success
        assert_eq!(checksum(&[]), 0);
        assert_eq!(checksum(&[1, 2, 3]), 6);
        assert_eq!(checksum(&payload), 8);
        {
            let result = TestAccount::new(Address::default(), vec![0; 8]);
            assert_eq!(process_checksum(slice::from_ref(&result), &payload), Ok(()));
            assert_eq!(result.data_vec(), 8u64.to_le_bytes().to_vec());
        }
    }
}
