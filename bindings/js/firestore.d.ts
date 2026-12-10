// Types for the Firestore-style API (firestore.js).

import * as native from './index';

export type DocumentData = { [field: string]: any };
export type WhereFilterOp =
  | '=='
  | '!='
  | '<'
  | '<='
  | '>'
  | '>='
  | 'in'
  | 'not-in'
  | 'array-contains'
  | 'array-contains-any';
export type OrderByDirection = 'asc' | 'desc';
export type Unsubscribe = () => void;

export declare const FieldValue: {
  serverTimestamp(): any;
  increment(n: number): any;
  arrayUnion(...elements: any[]): any;
  arrayRemove(...elements: any[]): any;
  delete(): any;
};

export declare class DocumentSnapshot<T extends DocumentData = DocumentData> {
  readonly ref: DocumentReference<T>;
  readonly id: string;
  readonly exists: boolean;
  data(): T | undefined;
  get(field: string): any;
}

export declare class QuerySnapshot<T extends DocumentData = DocumentData> {
  readonly docs: DocumentSnapshot<T>[];
  readonly size: number;
  readonly empty: boolean;
  forEach(fn: (doc: DocumentSnapshot<T>) => void): void;
}

export declare class Query<T extends DocumentData = DocumentData> {
  where(field: string, op: WhereFilterOp, value: any): Query<T>;
  orderBy(field: string, direction?: OrderByDirection): Query<T>;
  limit(n: number): Query<T>;
  offset(n: number): Query<T>;
  get(): QuerySnapshot<T>;
  onSnapshot(onNext: (snapshot: QuerySnapshot<T>) => void): Unsubscribe;
}

export declare class CollectionReference<T extends DocumentData = DocumentData> extends Query<T> {
  readonly id: string;
  readonly path: string;
  doc(id?: string): DocumentReference<T>;
  add(data: T): DocumentReference<T>;
}

export declare class DocumentReference<T extends DocumentData = DocumentData> {
  readonly id: string;
  readonly path: string;
  readonly parent: CollectionReference<T>;
  collection<U extends DocumentData = DocumentData>(id: string): CollectionReference<U>;
  get(): DocumentSnapshot<T>;
  set(data: T): void;
  update(data: Partial<T> | DocumentData): void;
  delete(): void;
  onSnapshot(onNext: (snapshot: DocumentSnapshot<T>) => void): Unsubscribe;
}

export declare class WriteBatch {
  set(ref: DocumentReference<any>, data: DocumentData): WriteBatch;
  delete(ref: DocumentReference<any>): WriteBatch;
  commit(): void;
}

export interface SyncOptions {
  projectId: string;
  databaseId?: string;
  authToken?: string;
  /** e.g. "127.0.0.1:8080" for the Firestore emulator */
  emulatorHost?: string;
  conflictResolution?: 'last-write-wins' | 'client-wins' | 'server-wins';
}

export interface StartSyncOptions {
  collections?: string[];
  intervalMs?: number;
  onError?: (error: Error) => void;
  onSync?: (report: native.SyncReport) => void;
}

export declare class Database {
  constructor(path: string);
  collection<T extends DocumentData = DocumentData>(path: string): CollectionReference<T>;
  doc<T extends DocumentData = DocumentData>(path: string): DocumentReference<T>;
  batch(): WriteBatch;
  loadRules(rules: string): void;
  enableSync(options: SyncOptions): void;
  syncNow(collections?: string[]): Promise<native.SyncReport>;
  startSync(options?: StartSyncOptions): () => void;
  markCollectionPending(collection: string): number;
  readonly pendingCount: number;
  flush(): void;
  compact(): native.CompactionStats;
  close(): void;
}

export { native };
