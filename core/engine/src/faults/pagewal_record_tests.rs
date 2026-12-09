//! The record form of the WAL, with the pager's internals in reach.
use super::*;
use std::fs;

fn value(i:u64,v:u8)->Vec<u8>{let mut b=vec![v;256];b[..8].copy_from_slice(&i.to_le_bytes());b}

/// A store in the record form with 120 rows, checkpointed.
fn seed(p:&Path){
    let before=pin_wal_records(Some(true));
    let opened=PageWalStore::open(p,true,32<<10);
    pin_wal_records(before);
    let mut s=opened.unwrap();
    for i in 0..120u64{s.put(&i.to_be_bytes(),&value(i,1)).unwrap();}s.commit().unwrap();s.checkpoint().unwrap();
}

/// A reader holds, for each page, the place and the checksum of the records
/// it was published with. Another record at the same place that verifies on
/// its own is not that page version: a reader, a checkpoint and a reopen all
/// refuse it, and none of them changes the WAL.
#[test]
fn a_valid_record_that_is_not_the_published_one_serves_no_reader_and_no_checkpoint(){
    let temp=tempfile::tempdir().unwrap();let p=temp.path().join("db");seed(&p);
    let mut s=PageWalStore::open(&p,false,32<<10).unwrap();
    s.put(&1u64.to_be_bytes(),&value(1,2)).unwrap();s.commit().unwrap();
    let form=s.pager.as_ref().unwrap().state.lock().unwrap().latest.form;
    assert!(form.records);
    let good=fs::read(p.join("wal")).unwrap();
    // The whole-page record of a leaf.
    let (mut at,mut found)=(0usize,None);
    while at<good.len(){
        let len=u32at(&good,at+4) as usize;let rec=&good[at..at+len];
        if records::kind(rec)==records::WHOLE && records::page(rec)>=2 {
            let mut page=[0u8;PAGE];records::expand_whole(records::body(rec),&mut page).unwrap();
            if PageRef::open(&page,records::page(rec)).unwrap().kind()==PageKind::Leaf {found=Some((at,len,page));break;}
        }
        at+=len;
    }
    let (at,len,mut page)=found.expect("a whole-page record of a leaf");
    let rec=&good[at..at+len];
    // The same page with one byte of a row different, as a record that
    // verifies: same place, same length, another checksum.
    let last=page.iter().rposition(|b|*b==2).expect("a byte of the new row");page[last]=3;
    let other=records::encode(records::WHOLE,records::page(rec),records::tx(rec),&records::whole_body(&page),form.seed);
    assert_eq!(other.len(),len);assert_ne!(other,rec);
    let snapshot=s.snapshot().unwrap();
    let (wal,_)=io::open_file(&p.join("wal"),IoMode::Buffered).unwrap();wal.write_at(&other,at as u64).unwrap();wal.sync_full().unwrap();
    assert!(snapshot.get(&1u64.to_be_bytes()).is_err(),"a record that verifies is not the published page version");
    drop(snapshot);let damaged=fs::read(p.join("wal")).unwrap();
    assert!(s.checkpoint().is_err());assert!(s.get(b"x").is_err());drop(s);
    assert_eq!(fs::read(p.join("wal")).unwrap(),damaged);
    assert!(PageWalStore::open(&p,false,32<<10).is_err());
    assert_eq!(fs::read(p.join("wal")).unwrap(),damaged);
    // With the published record back, the committed row is there.
    wal.write_at(&good[at..at+len],at as u64).unwrap();wal.sync_full().unwrap();
    let recovered=PageWalStore::open(&p,false,32<<10).unwrap();
    assert_eq!(recovered.get(&1u64.to_be_bytes()).unwrap(),Some(value(1,2)));
}

/// A rollback restores the committed state the writer holds instead of
/// reading the WAL again from its start. What it restores must be what that
/// read gives, field by field, after transactions that split pages, free
/// them and reuse them, across a checkpoint, in both WAL forms; and the
/// rows after it are the committed rows.
#[test]
fn a_rollback_from_memory_is_the_state_a_read_of_the_wal_gives(){
    use std::collections::BTreeMap;
    for records in [true,false]{
        let _frames=(!records).then(crate::internal::WalFrames::pin);
        let temp=tempfile::tempdir().unwrap();let p=temp.path().join("db");
        let mut s=PageWalStore::open(&p,true,256<<10).unwrap();
        let mut model:BTreeMap<Vec<u8>,Vec<u8>>=BTreeMap::new();
        let mut rng=7u64;
        let mut rollbacks=0;
        for round in 0..15u64{
            let before=model.clone();
            for _ in 0..300{
                rng=rng.wrapping_mul(6364136223846793005).wrapping_add(1442695040888963407);
                let k=((rng>>33)%2000).to_be_bytes().to_vec();
                if (rng>>20)%5==0 {s.delete(&k).unwrap();model.remove(&k);}
                else{let len=40+((rng>>40)%600) as usize;let mut v=vec![round as u8;len];v[..8].copy_from_slice(&k);
                    s.put(&k,&v).unwrap();model.insert(k,v);}
            }
            if round%3==2{
                let (memory,disk)=s.rollback_states().unwrap();
                assert_eq!(memory.as_deref(),Some(disk.as_str()),"records {records}, round {round}");
                s.rollback().unwrap();model=before;rollbacks+=1;
            }else{
                s.commit().unwrap();
                if round==7{s.checkpoint().unwrap();}
            }
            let mut rows=BTreeMap::new();s.scan(|k,v|{rows.insert(k.to_vec(),v.to_vec());true}).unwrap();
            assert!(rows==model,"records {records}, round {round}: rows differ from the model");
        }
        assert_eq!(rollbacks,5);
        drop(s);
        let s=PageWalStore::open(&p,false,256<<10).unwrap();
        let mut rows=BTreeMap::new();s.scan(|k,v|{rows.insert(k.to_vec(),v.to_vec());true}).unwrap();
        assert!(rows==model,"records {records}: rows differ after reopen");
    }
}

/// A reader opened by path beside a writer of the same process takes the
/// writer's committed page list instead of reading the WAL from its start:
/// its open reads a few pages, not the WAL. It sees exactly the published
/// rows and keeps them while the writer goes on. Once the writer is gone it
/// reads the files again, as a reader of another process does.
#[test]
fn a_reader_beside_a_writer_of_this_process_does_not_read_the_wal(){
    for records in [true,false]{
        let _frames=(!records).then(crate::internal::WalFrames::pin);
        let temp=tempfile::tempdir().unwrap();let p=temp.path().join("db");
        let mut s=PageWalStore::open(&p,true,256<<10).unwrap();
        for i in 0..2000u64{s.put(&i.to_be_bytes(),&value(i,1)).unwrap();}
        s.commit().unwrap();s.checkpoint().unwrap();
        // Many commits, kept in the WAL by a held reader.
        let hold=PageWalStore::open_snapshot(&p,64<<10).unwrap();
        for round in 2..40u8{
            for i in (0..2000u64).step_by(37){s.put(&i.to_be_bytes(),&value(i,round)).unwrap();}
            s.commit().unwrap();
        }
        let wal_bytes=fs::metadata(p.join("wal")).unwrap().len();
        let reads=|open:&dyn Fn()->PageWalStore|{
            s.take_file_io_stats();
            let r=open();
            let [_,wal]=s.take_file_io_stats().unwrap();
            (r,wal.2)
        };
        let admitted=FROM_WRITER.with(|c|c.get());
        let (fast,fast_reads)=reads(&||PageWalStore::open_snapshot(&p,64<<10).unwrap());
        assert_eq!(FROM_WRITER.with(|c|c.get()),admitted+1,"records {records}: the reader did not take the writer's state");
        // A reader of another process opens files of its own: its reads are
        // counted on them.
        let slow={let _wal=ReadTheWal::pin();PageWalStore::open_snapshot(&p,64<<10).unwrap()};
        let slow_reads=slow.take_file_io_stats().unwrap()[1].2;
        eprintln!("records {records}: WAL {wal_bytes} bytes; reader open read the WAL {fast_reads} times beside the writer, {slow_reads} times as another process");
        assert!(fast_reads<=4,"records {records}: {fast_reads} WAL reads");
        assert_eq!(FROM_WRITER.with(|c|c.get()),admitted+1,"records {records}: the pinned reader took the writer's state");
        let all=|r:&PageWalStore|{let mut v=Vec::new();r.scan(|k,x|{v.push((k.to_vec(),x.to_vec()));true}).unwrap();v};
        assert!(all(&fast)==all(&slow),"records {records}: the two readers see different rows");
        let seen=all(&fast);
        for i in (0..2000u64).step_by(37){s.put(&i.to_be_bytes(),&value(i,99)).unwrap();}
        s.commit().unwrap();
        assert!(all(&fast)==seen,"records {records}: the reader moved with the writer");
        drop((fast,slow,hold));
        drop(s);
        // No writer: the files are read, and the last commit is there.
        let r=PageWalStore::open_snapshot(&p,64<<10).unwrap();
        assert_eq!(FROM_WRITER.with(|c|c.get()),admitted+1,"records {records}: a reader took the state of a closed writer");
        assert_eq!(r.get(&0u64.to_be_bytes()).unwrap(),Some(value(0,99)));
    }
}
