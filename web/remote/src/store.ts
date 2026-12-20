let opening: Promise<IDBDatabase> | undefined;
function database() {
  return opening ??= new Promise<IDBDatabase>((resolve, reject) => {
    const request = indexedDB.open("fuigo-remote", 1);
    request.onupgradeneeded = () => request.result.createObjectStore("state");
    request.onsuccess = () => resolve(request.result);
    request.onerror = () => reject(Error("Phone storage unavailable"));
  });
}

async function transaction<T>(mode: IDBTransactionMode, operation: (store: IDBObjectStore) => IDBRequest<T>) {
  const db = await database();
  return new Promise<T>((resolve, reject) => {
    const tx = db.transaction("state", mode);
    const request = operation(tx.objectStore("state"));
    tx.oncomplete = () => resolve(request.result);
    tx.onabort = () => reject(Error("Phone storage unavailable"));
  });
}

export const get = <T>(key: string) => transaction<T | undefined>("readonly", store => store.get(key));
export const put = <T>(key: string, value: T) => transaction("readwrite", store => store.put(value, key));
export const remove = (key: string) => transaction("readwrite", store => store.delete(key));
// The DOM typing nests the promise (Promise<Promise<T>>); awaiting flattens it back to T.
export const lock = async <T>(task: () => Promise<T>) => await navigator.locks.request("fuigo-remote", task);
