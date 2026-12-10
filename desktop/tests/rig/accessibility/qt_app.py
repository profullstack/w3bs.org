"""Qt 6 target: what it receives, it writes to the file given as the first argument."""
import json, sys
from PyQt6.QtWidgets import (QApplication, QCheckBox, QLabel, QLineEdit, QListWidget, QMessageBox, QPushButton, QSlider, QVBoxLayout, QWidget)
from PyQt6.QtCore import Qt

out = sys.argv[1]
state = {"saved": 0, "name": "", "wrap": False, "pick": "", "volume": 10}


def put(**kw):
    state.update(kw)
    json.dump(state, open(out, "w"))


app = QApplication(sys.argv[:1])
app.setApplicationName("qt target")
w = QWidget()
w.setWindowTitle("Qt target")
box = QVBoxLayout(w)
name = QLineEdit(accessibleName="Name")
name.textChanged.connect(lambda t: put(name=t))
pw = QLineEdit(accessibleName="Secret", echoMode=QLineEdit.EchoMode.Password, text="hunter2")
wrap = QCheckBox("Wrap lines")
wrap.toggled.connect(lambda b: put(wrap=b))
lst = QListWidget(accessibleName="Fruit")
lst.addItems(["Apple", "Pear", "Plum"])
lst.itemSelectionChanged.connect(lambda: put(pick="".join(i.text() for i in lst.selectedItems())))
vol = QSlider(Qt.Orientation.Horizontal, accessibleName="Volume", maximum=100, value=10)
vol.valueChanged.connect(lambda v: put(volume=v))
save = QPushButton("Save")


def ask():
    put(saved=state["saved"] + 1)
    m = QMessageBox(w)
    m.setWindowTitle("Saved!")
    m.setText("It is saved")
    m.exec()


save.clicked.connect(ask)
dead = QPushButton("Print", enabled=False)
for x in (name, pw, wrap, lst, vol, save, dead, QLabel("Plain words")):
    box.addWidget(x)
w.show()
put()
app.exec()
