set pagination off
set confirm off
source scripts/gdb/machina-gdb.py
source scripts/gdb/machina-gdb.py
python
import os, sys
sys.path.insert(0, os.path.abspath("scripts/gdb/test"))
import smoke
smoke.run_all()
end
detach
quit
