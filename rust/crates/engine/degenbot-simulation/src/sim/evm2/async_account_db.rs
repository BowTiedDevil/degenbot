use std::future::Future;
use std::pin::Pin;

use ::evm2::bytecode::Bytecode;
use ::evm2::evm::r#async::{AsyncDatabase, AsyncDb};
use ::evm2::evm::{AccountInfo, DbResult, DynDatabase, NonStaticAny};
use ::evm2::interpreter::Word;
use ::evm2::{BaseEvmTypes, DatabaseError, Evm};
use alloy::primitives::{Address, B256};
use futures_util::FutureExt;

type ErasedResult<T> = Result<T, DatabaseError>;
type ErasedFuture<'a, T> = Pin<Box<dyn Future<Output = ErasedResult<T>> + Send + 'a>>;

trait ErasedAsyncDatabase {
    fn get_account(&mut self, address: Address) -> ErasedFuture<'_, Option<AccountInfo>>;
    fn get_code_by_hash(&mut self, code_hash: B256) -> ErasedFuture<'_, Bytecode>;
    fn get_storage(&mut self, address: Address, key: Word) -> ErasedFuture<'_, Word>;
    fn get_block_hash(&mut self, number: Word) -> ErasedFuture<'_, B256>;
}

fn erase<'a, F, T, E>(future: F, is_fatal: fn(&E) -> bool) -> ErasedFuture<'a, T>
where
    F: Future<Output = Result<T, E>> + Send + 'a,
    T: 'a,
    E: std::error::Error + Send + Sync + 'static,
{
    Box::pin(future.map(move |result| {
        result.map_err(|error| {
            let fatal = is_fatal(&error);
            DatabaseError::new(error, fatal)
        })
    }))
}

impl<D: AsyncDatabase> ErasedAsyncDatabase for D {
    fn get_account(&mut self, address: Address) -> ErasedFuture<'_, Option<AccountInfo>> {
        erase(AsyncDatabase::get_account(self, address), D::is_fatal)
    }

    fn get_code_by_hash(&mut self, code_hash: B256) -> ErasedFuture<'_, Bytecode> {
        erase(
            AsyncDatabase::get_code_by_hash(self, code_hash),
            D::is_fatal,
        )
    }

    fn get_storage(&mut self, address: Address, key: Word) -> ErasedFuture<'_, Word> {
        erase(AsyncDatabase::get_storage(self, address, key), D::is_fatal)
    }

    fn get_block_hash(&mut self, number: Word) -> ErasedFuture<'_, B256> {
        erase(AsyncDatabase::get_block_hash(self, number), D::is_fatal)
    }
}

struct BoxedAsyncDatabase<'a> {
    inner: Box<dyn ErasedAsyncDatabase + 'a>,
}

impl AsyncDatabase for BoxedAsyncDatabase<'_> {
    type Error = DatabaseError;

    fn is_fatal(error: &Self::Error) -> bool {
        error.is_fatal()
    }

    fn get_account(
        &mut self,
        address: Address,
    ) -> impl Future<Output = ErasedResult<Option<AccountInfo>>> + Send + '_ {
        self.inner.get_account(address)
    }

    fn get_code_by_hash(
        &mut self,
        code_hash: B256,
    ) -> impl Future<Output = ErasedResult<Bytecode>> + Send + '_ {
        self.inner.get_code_by_hash(code_hash)
    }

    fn get_storage(
        &mut self,
        address: Address,
        key: Word,
    ) -> impl Future<Output = ErasedResult<Word>> + Send + '_ {
        self.inner.get_storage(address, key)
    }

    fn get_block_hash(
        &mut self,
        number: Word,
    ) -> impl Future<Output = ErasedResult<B256>> + Send + '_ {
        self.inner.get_block_hash(number)
    }
}

/// Upstream `AsyncDb` with a recoverable concrete type for async native-balance reads.
pub struct AsyncAccountDb<'a> {
    inner: AsyncDb<BoxedAsyncDatabase<'a>>,
}

impl<'a> AsyncAccountDb<'a> {
    #[must_use]
    pub fn new<D: AsyncDatabase + 'a>(db: D) -> Self {
        Self {
            inner: AsyncDb::new(BoxedAsyncDatabase {
                inner: Box::new(db),
            }),
        }
    }

    async fn get_account_async(&mut self, address: Address) -> DbResult<Option<AccountInfo>> {
        AsyncDatabase::get_account(self.inner.inner_mut(), address).await
    }
}

impl DynDatabase for AsyncAccountDb<'_> {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        self.inner.get_account(address)
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        self.inner.get_code_by_hash(code_hash)
    }

    fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
        self.inner.get_storage(address, key)
    }

    fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
        self.inner.get_block_hash(number)
    }
}

pub(crate) enum SequenceDatabase<'a, 'b> {
    Async(&'b mut AsyncAccountDb<'a>),
    Other(&'b mut (dyn DynDatabase + 'a)),
}

impl<'a, 'b> SequenceDatabase<'a, 'b> {
    pub(crate) fn new(initial: &'b mut (dyn DynDatabase + 'a)) -> Self {
        let initial = unwrap_dyn(initial);
        if NonStaticAny::type_id(&*initial) == typeid::of::<AsyncAccountDb>() {
            let db = unsafe { initial.downcast_mut_unchecked::<AsyncAccountDb>() };
            Self::Async(db)
        } else {
            Self::Other(initial)
        }
    }

    async fn get_account_async(
        &mut self,
        address: Address,
    ) -> Option<DbResult<Option<AccountInfo>>> {
        match self {
            Self::Async(db) => Some(db.get_account_async(address).await),
            Self::Other(_) => None,
        }
    }
}

impl DynDatabase for SequenceDatabase<'_, '_> {
    fn get_account(&mut self, address: &Address) -> DbResult<Option<AccountInfo>> {
        match self {
            Self::Async(db) => db.get_account(address),
            Self::Other(db) => db.get_account(address),
        }
    }

    fn get_code_by_hash(&mut self, code_hash: &B256) -> DbResult<Bytecode> {
        match self {
            Self::Async(db) => db.get_code_by_hash(code_hash),
            Self::Other(db) => db.get_code_by_hash(code_hash),
        }
    }

    fn get_storage(&mut self, address: &Address, key: &Word) -> DbResult<Word> {
        match self {
            Self::Async(db) => db.get_storage(address, key),
            Self::Other(db) => db.get_storage(address, key),
        }
    }

    fn get_block_hash(&mut self, number: &Word) -> DbResult<B256> {
        match self {
            Self::Async(db) => db.get_block_hash(number),
            Self::Other(db) => db.get_block_hash(number),
        }
    }
}

fn unwrap_dyn<'a, 'b>(mut db: &'b mut (dyn DynDatabase + 'a)) -> &'b mut (dyn DynDatabase + 'a) {
    while NonStaticAny::type_id(&**db) == typeid::of::<&mut dyn DynDatabase>() {
        db = unsafe { db.downcast_mut_unchecked::<&mut dyn DynDatabase>() };
    }
    db
}

fn downcast<T: NonStaticAny>(db: &mut dyn DynDatabase) -> Option<&mut T> {
    let db = unwrap_dyn(db);
    if NonStaticAny::type_id(&*db) != typeid::of::<T>() {
        return None;
    }
    // The type ID establishes T; the erased database retains its original lifetime parameters.
    Some(unsafe { db.downcast_mut_unchecked() })
}

pub(crate) async fn read_account_info_async(
    evm: &mut Evm<'_, BaseEvmTypes>,
    address: &Address,
) -> DbResult<Option<AccountInfo>> {
    evm.overlay_db()
        .bal_context
        .get_bal_account(address)
        .map_err(|error| DatabaseError::new(error, false))?;

    if !evm.overlay_db().cache.accounts.contains_key(address) {
        let response = {
            let db = evm.database_mut();
            if let Some(db) = downcast::<AsyncAccountDb>(db) {
                Some(db.get_account_async(*address).await)
            } else if let Some(db) = downcast::<SequenceDatabase>(db) {
                db.get_account_async(*address).await
            } else {
                None
            }
        };
        let Some(info) = response else {
            return evm.read_account_info(address);
        };
        match info? {
            Some(info) => evm.overlay_db_mut().insert_account_info(address, info),
            None => {
                evm.overlay_db_mut().cache.accounts.insert(*address, None);
            }
        }
    }
    evm.read_account_info(address)
}
